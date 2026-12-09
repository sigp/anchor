use std::{collections::HashMap, convert::Into, sync::Arc, time::Duration};

use duties_tracker::DutiesProvider;
use fork::{Fork, ForkSchedule};
use openssl::{pkey::Public, rsa::Rsa};
use slot_clock::SlotClock;
use ssv_types::{
    CommitteeInfo, IndexSet, OperatorId, Round, Slot, VariableList,
    consensus::{GloasBeaconVote, MaxAggregatedAttestationBytes, QbftMessage, QbftMessageType},
    message::SignedSSVMessage,
    msgid::Role,
    quorum_size,
};
use ssz::Decode;
use typenum::{U13, Unsigned};
use types::Epoch;

use crate::{
    FIRST_ROUND, ValidatedSSVMessage, ValidationContext, ValidationFailure, duty_state::DutyState,
    hash_data, slot_start_time, validate_beacon_duty, validate_duty_count, validate_role_for_fork,
    validate_slot_time, verify_message_signatures,
};

// SSZ bytes outside `data_ssz` when `ProposerConsensusData` holds a duty with 13 sync indices.
const MAX_PROPOSER_CONSENSUS_DATA_OVERHEAD: usize = 228;
// Validator index, aggregate offset and selection proof.
const AGGREGATE_AND_PROOF_OVERHEAD: usize = 8 + 4 + 96;

pub(crate) fn validate_consensus_message(
    validation_context: ValidationContext<impl SlotClock>,
    duty_state: &mut DutyState,
    duty_provider: Arc<impl DutiesProvider>,
) -> Result<ValidatedSSVMessage, ValidationFailure> {
    // Decode message to QbftMessage
    let consensus_message = match QbftMessage::from_ssz_bytes(
        validation_context.signed_ssv_message.ssv_message().data(),
    ) {
        Ok(msg) => msg,
        Err(err) => return Err(ValidationFailure::UndecodableMessageData(err)),
    };

    // Validate role is allowed for the fork active at this slot
    let slot = Slot::new(consensus_message.height);
    validate_role_for_fork(slot, &validation_context)?;

    // Call the existing semantic validation
    validate_consensus_message_semantics(
        validation_context.signed_ssv_message,
        &consensus_message,
        validation_context.committee_info,
        validation_context.operator_pub_keys,
    )?;

    validate_qbft_logic(&validation_context, &consensus_message, duty_state)?;

    validate_qbft_message_by_duty_logic(
        &validation_context,
        &consensus_message,
        duty_state,
        duty_provider,
    )?;

    verify_message_signatures(
        validation_context.signed_ssv_message,
        validation_context.operator_pub_keys,
    )?;

    duty_state.update_for_consensus_message(
        validation_context.signed_ssv_message,
        &consensus_message,
        Some(validation_context.received_from),
    );

    // Return the validated message
    Ok(ValidatedSSVMessage::QbftMessage(consensus_message))
}

pub(crate) fn validate_consensus_message_semantics(
    signed_ssv_message: &SignedSSVMessage,
    consensus_message: &QbftMessage,
    committee_info: &CommitteeInfo,
    operator_pub_keys: &HashMap<OperatorId, Rsa<Public>>,
) -> Result<(), ValidationFailure> {
    let signers = signed_ssv_message.operator_ids().len();

    let required_quorum = quorum_size(committee_info.committee_members.len());
    let msg_type = consensus_message.qbft_message_type;

    let role = signed_ssv_message
        .ssv_message()
        .msg_id()
        .role()
        .ok_or(ValidationFailure::InvalidRole)?;
    // Only roles that run QBFT may carry a consensus value.
    let max_round = role
        .max_round()
        .ok_or(ValidationFailure::UnexpectedConsensusMessage)?;

    if signers > 1 {
        // Rule: Decided msg with different type than Commit
        if msg_type != QbftMessageType::Commit {
            return Err(ValidationFailure::NonDecidedWithMultipleSigners {
                got: signers,
                want: 1,
            });
        }

        // Rule: Number of signers must be >= quorum size
        if signers < required_quorum {
            return Err(ValidationFailure::DecidedNotEnoughSigners {
                got: signers,
                want: required_quorum,
            });
        }
    }

    let full_data = signed_ssv_message.full_data();
    if !full_data.is_empty() {
        // Rule: Prepare or commit messages must not have full data
        if msg_type == QbftMessageType::Prepare
            || (msg_type == QbftMessageType::Commit && signers == 1)
        {
            return Err(ValidationFailure::PrepareOrCommitWithFullData);
        }

        // go-ssv #3244 uses the largest consensus value for each role across forks.
        // `Proposer` and `AggregatorCommittee` retain the `SignedSSVMessage` SSZ limit.
        let role_limit = match role {
            Role::Committee => Some(<GloasBeaconVote as ssz::Encode>::ssz_fixed_len()),
            Role::Aggregator => Some(
                MAX_PROPOSER_CONSENSUS_DATA_OVERHEAD
                    + AGGREGATE_AND_PROOF_OVERHEAD
                    + MaxAggregatedAttestationBytes::USIZE,
            ),
            // Each contribution has an SSZ offset, a selection proof and the contribution body.
            Role::SyncCommittee => {
                Some(MAX_PROPOSER_CONSENSUS_DATA_OVERHEAD + U13::USIZE * (4 + 96 + 160))
            }
            _ => None,
        };
        if let Some(max) = role_limit
            && full_data.len() > max
        {
            return Err(ValidationFailure::FullDataTooBigForRole {
                role,
                got: full_data.len(),
                max,
            });
        }

        let hashed_full_data = hash_data(full_data);
        // Rule: Full data hash must match root
        if hashed_full_data != consensus_message.root {
            return Err(ValidationFailure::InvalidHash);
        }
    }

    if consensus_message.round == 0 {
        return Err(ValidationFailure::ZeroRound);
    }

    if consensus_message.round > max_round {
        return Err(ValidationFailure::RoundTooHigh);
    }

    // Rule: consensus message must have the same identifier as the ssv message's identifier
    if consensus_message.identifier != VariableList::from(signed_ssv_message.ssv_message().msg_id())
    {
        return Err(ValidationFailure::MismatchedIdentifier {
            got: hex::encode(&*consensus_message.identifier),
            want: hex::encode(signed_ssv_message.ssv_message().msg_id()),
        });
    }

    validate_justifications(consensus_message, operator_pub_keys, true)?;

    Ok(())
}

pub(crate) fn validate_justifications(
    consensus_message: &QbftMessage,
    operator_pub_keys: &HashMap<OperatorId, Rsa<Public>>,
    check_inner_justifications: bool,
) -> Result<(), ValidationFailure> {
    // Rule: Can only exist for Proposal messages
    let prepare_justifications = &consensus_message.prepare_justification;
    if !prepare_justifications.is_empty()
        && consensus_message.qbft_message_type != QbftMessageType::Proposal
    {
        return Err(ValidationFailure::UnexpectedPrepareJustifications);
    }

    // Rule: Can only exist for Proposal or Round-Change messages
    let round_change_justifications = &consensus_message.round_change_justification;
    if !round_change_justifications.is_empty()
        && consensus_message.qbft_message_type != QbftMessageType::Proposal
        && consensus_message.qbft_message_type != QbftMessageType::RoundChange
    {
        return Err(ValidationFailure::UnexpectedRoundChangeJustifications);
    }

    // Validate prepare justifications
    validate_justification_list(
        prepare_justifications,
        operator_pub_keys,
        check_inner_justifications,
    )?;

    // Validate round change justifications
    validate_justification_list(
        round_change_justifications,
        operator_pub_keys,
        check_inner_justifications,
    )?;

    Ok(())
}

/// Helper function to validate a list of justifications with generic length parameter
fn validate_justification_list<N: Unsigned>(
    justifications: &VariableList<VariableList<u8, N>, U13>,
    operator_pub_keys: &HashMap<OperatorId, Rsa<Public>>,
    check_inner_justifications: bool,
) -> Result<(), ValidationFailure> {
    justifications.iter().try_for_each(|signed_message_bytes| {
        // Parse the SignedSSVMessage from bytes
        let signed_message = SignedSSVMessage::from_ssz_bytes(signed_message_bytes)
            .map_err(|_| ValidationFailure::MalformedJustifications)?;

        verify_message_signatures(&signed_message, operator_pub_keys)?;

        // Also check the justifications' justifications
        if check_inner_justifications {
            validate_justifications(
                &QbftMessage::from_ssz_bytes(signed_message.ssv_message().data())
                    .map_err(|_| ValidationFailure::MalformedJustifications)?,
                operator_pub_keys,
                false,
            )?;
        }
        Ok(())
    })
}

pub(crate) fn validate_qbft_logic(
    validation_context: &ValidationContext<impl SlotClock>,
    consensus_message: &QbftMessage,
    duty_state: &mut DutyState,
) -> Result<(), ValidationFailure> {
    let signed_ssv_message = validation_context.signed_ssv_message;

    // Rule: For proposals, signer must be the leader
    let signers = signed_ssv_message.operator_ids();
    if consensus_message.qbft_message_type == QbftMessageType::Proposal {
        let Some(&signer) = signers.first() else {
            return Err(ValidationFailure::NoSigners);
        };

        let mut committee = validation_context.committee_info.committee_members.clone();
        let leader = round_robin_proposer(
            consensus_message.height,
            consensus_message.round.into(),
            &mut committee,
            validation_context.slots_per_epoch,
            &validation_context.fork_schedule,
        )?;

        if signer != leader {
            return Err(ValidationFailure::SignerNotLeader { signer, leader });
        }
    }

    // Create slot from height
    let msg_slot = Slot::new(consensus_message.height);

    // Check validation rules for each signer
    for signer in signers {
        // Get or create the operator state first, then check if there's a signer state
        let Some(signer_state) = duty_state
            .get_or_create_operator(signer)
            .get_signer_state(&msg_slot)
        else {
            continue;
        };

        if signers.len() == 1 {
            // Single-signer validation rules (non-decided messages)

            // Rule: Ignore if peer already advanced to a later round
            if consensus_message.round < signer_state.round {
                // Signers aren't allowed to decrease their round.
                // If they've sent a future message due to clock error,
                // they'd have to wait for the next slot/round to be accepted.
                return Err(ValidationFailure::RoundAlreadyAdvanced {
                    got: consensus_message.round,
                    want: signer_state.round,
                });
            }

            if consensus_message.round == signer_state.round {
                // Rule: Peer must not send two proposals with different data.
                // We separately verify that the root in the message matches the data.
                if !signed_ssv_message.full_data().is_empty()
                    && signer_state
                        .proposal_hash
                        .as_ref()
                        .is_some_and(|hash| hash != consensus_message.root)
                {
                    return Err(ValidationFailure::DifferentProposalData);
                }

                signer_state.validate_consensus_message_limits(
                    signed_ssv_message,
                    consensus_message.qbft_message_type,
                    &validation_context.received_from,
                )?;
            }
        } else if signers.len() > 1 {
            // Rule: Decided msg can't have the same signers as previously sent before for the same
            // duty
            if signer_state.has_seen_signers(signers) {
                return Err(ValidationFailure::DecidedWithSameSigners);
            }
        }
    }

    Ok(())
}

const ALLOWED_ROUNDS_IN_PAST: u64 = 2;
const ALLOWED_ROUNDS_IN_FUTURE: u64 = 1;

/// Determines the leader for a given height and round using round robin
fn round_robin_proposer(
    height: u64,
    round: Round,
    committee: &mut IndexSet<OperatorId>,
    slots_per_epoch: u64,
    fork_schedule: &ForkSchedule,
) -> Result<OperatorId, ValidationFailure> {
    if committee.is_empty() {
        return Err(ValidationFailure::NonExistentCommitteeID);
    }

    // Sort the committee to ensure deterministic leader selection
    committee.sort_unstable();

    let first_round_index = height % committee.len() as u64;

    let epoch = Epoch::new(height / slots_per_epoch);

    // Include epoch to shift leader rotation across epoch boundaries
    let eth_epoch = if fork_schedule.active_fork(epoch) >= Fork::Boole {
        epoch.into()
    } else {
        0
    };

    let round: u64 = round.into();
    let index = (first_round_index + round - FIRST_ROUND + eth_epoch) % committee.len() as u64;

    // Get the operator at the calculated index
    Ok(committee[index as usize])
}

/// Validate that the message round is within the allowed spread
fn validate_round_in_allowed_spread(
    consensus_message: &QbftMessage,
    validation_context: &ValidationContext<impl SlotClock>,
    slot: Slot,
) -> Result<(), ValidationFailure> {
    let head_start_intervals = match validation_context.role {
        Role::Committee => 1,
        Role::Aggregator | Role::SyncCommittee | Role::AggregatorCommittee => 2,
        // Proposer rounds are timed from local round entry and cannot be estimated from the slot.
        Role::Proposer
        | Role::ValidatorRegistration
        | Role::VoluntaryExit
        | Role::PTCAttester
        | Role::ProposerPreferences => return Ok(()),
    };

    let slot_start_time = slot_start_time(slot, validation_context.slot_clock.clone())
        .map_err(|_| ValidationFailure::SlotStartTimeNotFound { slot })?;
    let since_slot_start = validation_context
        .received_at
        .duration_since(slot_start_time)
        .unwrap_or_default();

    // Match Go's interval and choose the fork by duty slot, including for late Fulu messages.
    let epoch = slot.epoch(validation_context.slots_per_epoch);
    let gloas = validation_context
        .spec
        .fork_name_at_epoch(epoch)
        .gloas_enabled();
    let intervals_per_slot = if gloas { 4 } else { 3 };
    let head_start =
        validation_context.slot_clock.slot_duration() / intervals_per_slot * head_start_intervals;
    let estimated_round = current_estimated_round(since_slot_start.saturating_sub(head_start));

    let lowest_allowed = u64::from(estimated_round)
        .saturating_sub(ALLOWED_ROUNDS_IN_PAST)
        .max(FIRST_ROUND);
    let highest_allowed =
        (estimated_round + ALLOWED_ROUNDS_IN_FUTURE).ok_or(ValidationFailure::RoundOverflow)?;

    // Check if the round is within allowed spread
    if consensus_message.round < lowest_allowed || consensus_message.round > highest_allowed.into()
    {
        return Err(ValidationFailure::EstimatedRoundNotInAllowedSpread {
            got: format!(
                "{} ({} role)",
                consensus_message.round, validation_context.role
            ),
            want: format!(
                "between {} and {} ({} role) / {:?} passed",
                lowest_allowed, highest_allowed, validation_context.role, since_slot_start
            ),
        });
    }

    Ok(())
}

/// Constants for round timeouts
const QUICK_TIMEOUT_THRESHOLD: u64 = 8;
const QUICK_TIMEOUT: Duration = Duration::from_secs(2);
const SLOW_TIMEOUT: Duration = Duration::from_secs(120);

/// Calculates the current estimated round based on time since the role's head start,
/// using quick timeouts for early rounds and slow timeouts for later rounds
fn current_estimated_round(since_head_start: Duration) -> Round {
    // Calculate quick round delta
    let delta_quick = since_head_start.as_secs() / QUICK_TIMEOUT.as_secs();

    // Calculate the current round assuming quick timeouts
    let current_quick_round = FIRST_ROUND + delta_quick;

    // If we're in the quick timeout phase, return the quick round
    if current_quick_round <= QUICK_TIMEOUT_THRESHOLD {
        return current_quick_round.into();
    }

    // Otherwise we're in the slow phase
    // Calculate how much time has passed since we entered the slow phase
    let time_in_quick_phase = QUICK_TIMEOUT * QUICK_TIMEOUT_THRESHOLD as u32;
    let since_first_slow_round = since_head_start.saturating_sub(time_in_quick_phase);

    // Calculate how many slow rounds have passed
    let delta_slow = since_first_slow_round.as_secs() / SLOW_TIMEOUT.as_secs();

    // In the Go code:
    // estimatedRound := roundtimer.QuickTimeoutThreshold + specqbft.FirstRound +
    // specqbft.Round(delta)
    (QUICK_TIMEOUT_THRESHOLD + FIRST_ROUND + delta_slow).into()
}

/// Validates QBFT messages based on beacon chain duties
pub(crate) fn validate_qbft_message_by_duty_logic(
    validation_context: &ValidationContext<impl SlotClock>,
    consensus_message: &QbftMessage,
    duty_state: &mut DutyState,
    duty_provider: Arc<impl DutiesProvider>,
) -> Result<(), ValidationFailure> {
    let role = validation_context.role;
    let signed_ssv_message = validation_context.signed_ssv_message;

    // Rule: Height must not be "old". I.e., signer must not have already advanced to a later slot.
    // Skip for committee roles
    if !role.is_committee_role() {
        for &signer in signed_ssv_message.operator_ids() {
            let signer_state = duty_state.get_or_create_operator(&signer);
            let max_slot = signer_state.max_slot();
            if max_slot > consensus_message.height {
                return Err(ValidationFailure::SlotAlreadyAdvanced {
                    got: consensus_message.height,
                    want: max_slot.as_u64(),
                });
            }
        }
    }

    let msg_slot = Slot::new(consensus_message.height);
    let randao_msg = false; // Default to false as in the Go code

    validate_beacon_duty(
        validation_context,
        msg_slot,
        randao_msg,
        duty_provider.clone(),
    )?;

    // Rule: current slot(height) must be between duty's starting slot and:
    // - duty's starting slot + 34 (committee and aggregation)
    // - duty's starting slot + 3 (other types)
    validate_slot_time(msg_slot, validation_context)?;

    // Match Go's check order so expired traffic retains its slot-time verdict.
    if signed_ssv_message.operator_ids().len() == 1 {
        validate_round_in_allowed_spread(consensus_message, validation_context, msg_slot)?;
    }

    // Rule: valid number of duties per epoch
    for &signer in signed_ssv_message.operator_ids() {
        let operator_state = duty_state.get_or_create_operator(&signer);
        validate_duty_count(
            validation_context,
            msg_slot,
            operator_state,
            duty_provider.clone(),
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        time::{SystemTime, UNIX_EPOCH},
    };

    use bls::{Hash256, PublicKeyBytes};
    use libp2p::PeerId;
    use openssl::hash::MessageDigest;
    use ssv_types::{
        OperatorId, RSA_SIGNATURE_SIZE, ValidatorIndex, VariableList,
        consensus::{QbftMessage, QbftMessageType},
        domain_type::DomainType,
        message::{MsgType, SSVMessage, SignedSSVMessage},
        msgid::{DutyExecutor, MessageId, Role},
    };
    use ssz::Encode;

    use super::*;
    use crate::{
        LATE_MESSAGE_MARGIN, LATE_SLOT_ALLOWANCE, MessageAcceptance, ValidatedSSVMessage,
        duty_limit,
        tests::{
            FOUR_NODE_COMMITTEE, SINGLE_NODE_COMMITTEE, create_committee_info,
            create_operator_pub_keys, generate_random_rsa_public_keys, generate_test_key_pair,
            test_peer,
        },
        validate_ssv_message,
    };

    // Assert helpers for common validation patterns
    fn assert_validation_error<T, F>(
        result: Result<T, ValidationFailure>,
        expected_error: F,
        error_name: &str,
    ) where
        F: Fn(&ValidationFailure) -> bool,
    {
        match result {
            Ok(_) => panic!("Expected validation to fail with {error_name}"),
            Err(failure) => {
                assert!(
                    expected_error(&failure),
                    "Expected {error_name} error, got: {failure:?}"
                );
            }
        }
    }

    fn assert_qbft_message_accepted(
        result: Result<ValidatedSSVMessage, ValidationFailure>,
        context: &str,
    ) {
        match result {
            Ok(ValidatedSSVMessage::QbftMessage(_)) => {} // success
            Err(e) => panic!("{context}: Expected QbftMessage to be accepted, got error: {e:?}"),
            Ok(other) => panic!("{context}: Expected QbftMessage variant, got: {other:?}"),
        }
    }

    fn generate_fork_schedule() -> Arc<ForkSchedule> {
        Arc::new(ForkSchedule::new(
            Fork::Alan,
            DomainType::default(),
            "testing",
        ))
    }

    fn validate_signed_commit_at(
        role: Role,
        height: u64,
        elapsed_ms: u64,
        round: u64,
        gloas_epoch: Option<u64>,
        signer_count: u64,
    ) -> Result<ValidatedSSVMessage, ValidationFailure> {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let signers: Vec<_> = (1..=signer_count).map(OperatorId).collect();
        let (private_keys, public_keys): (Vec<_>, Vec<_>) =
            signers.iter().map(|_| generate_test_key_pair()).unzip();
        let operator_pub_keys =
            create_operator_pub_keys(committee_info.committee_members.clone(), public_keys);

        let mut message = QbftMessageBuilder::new(role, QbftMessageType::Commit)
            .with_height(height)
            .with_round(round)
            .build();
        let full_data = if signer_count == 1 {
            vec![]
        } else {
            let full_data = vec![1];
            message.root = Hash256::from(hash_data(&full_data));
            full_data
        };
        let signed_message =
            create_signed_consensus_message(message, signers, full_data, private_keys);

        let slot_clock =
            ManualSlotClock::new(Slot::new(0), Duration::ZERO, Duration::from_secs(12));
        slot_clock.set_slot(height);
        slot_clock.advance_time(Duration::from_millis(elapsed_ms));
        let fork_schedule = if role == Role::AggregatorCommittee {
            crate::tests::generate_fork_schedule(Fork::Boole)
        } else {
            generate_fork_schedule()
        };
        let context = ValidationContext {
            signed_ssv_message: &signed_message,
            committee_info: &committee_info,
            role,
            received_from: test_peer(),
            received_at: UNIX_EPOCH + slot_clock.now_duration().unwrap(),
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &operator_pub_keys,
            fork_schedule,
            spec: spec_with_gloas(gloas_epoch),
        };

        validate_ssv_message(
            context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider::default()),
        )
    }

    fn assert_round_spread_ignored(result: Result<ValidatedSSVMessage, ValidationFailure>) {
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::EstimatedRoundNotInAllowedSpread { .. }
                ) && crate::MessageAcceptance::from(failure) == crate::MessageAcceptance::Ignore
            },
            "round spread classified as Ignore",
        );
    }

    #[test]
    fn round_spread_admits_only_the_inclusive_go_window() {
        // At +9.5s in Gloas, the committee's 3s head start leaves 6.5s of round time.
        // This is round 4, allowing rounds 2 through 5 inclusive.
        for (round, accepted) in [(1, false), (2, true), (5, true), (6, false)] {
            let result = validate_signed_commit_at(Role::Committee, 32, 9_500, round, Some(1), 1);
            if accepted {
                assert_qbft_message_accepted(result, &format!("round {round} is in [2, 5]"));
            } else {
                assert_round_spread_ignored(result);
            }
        }
    }

    #[test]
    fn round_spread_uses_the_duty_slot_fork_after_activation() {
        // Slot 31 is Fulu, even though the message arrives during slot 32 at +13.5s.
        // With the Fulu head start round 3 just fits. A Gloas estimate would exclude it.
        let result = validate_signed_commit_at(Role::Committee, 31, 13_500, 3, Some(1), 1);
        assert_qbft_message_accepted(result, "round 3 is in the Fulu window");
    }

    #[test]
    fn round_spread_uses_two_intervals_for_aggregation_and_contribution() {
        for role in [
            Role::Aggregator,
            Role::SyncCommittee,
            Role::AggregatorCommittee,
        ] {
            for (gloas_epoch, round_two_ms) in [(None, 10_000), (Some(1), 8_000)] {
                let before =
                    validate_signed_commit_at(role, 32, round_two_ms - 1, 3, gloas_epoch, 1);
                assert_round_spread_ignored(before);

                let at = validate_signed_commit_at(role, 32, round_two_ms, 3, gloas_epoch, 1);
                assert_qbft_message_accepted(at, "round 3 is in [1, 3] as round 2 begins");
            }
        }
    }

    #[test]
    fn round_spread_respects_the_head_start_and_shifted_slow_round() {
        let before_head_start =
            validate_signed_commit_at(Role::Committee, 32, 1_500, 2, Some(1), 1);
        assert_qbft_message_accepted(before_head_start, "round 2 is in [1, 2]");

        let before_slow_round =
            validate_signed_commit_at(Role::Committee, 32, 18_999, 6, Some(1), 1);
        assert_qbft_message_accepted(before_slow_round, "round 6 is in [6, 9]");

        let at_slow_round = validate_signed_commit_at(Role::Committee, 32, 19_000, 6, Some(1), 1);
        assert_round_spread_ignored(at_slow_round);
    }

    #[test]
    fn round_spread_exempts_proposer_and_decided_commits() {
        let proposer = validate_signed_commit_at(Role::Proposer, 32, 9_500, 1, Some(1), 1);
        assert_qbft_message_accepted(proposer, "proposer round 1 bypasses the spread");

        let decided = validate_signed_commit_at(Role::Committee, 32, 9_500, 1, Some(1), 3);
        assert_qbft_message_accepted(decided, "signed quorum commit bypasses the spread");
    }

    #[test]
    fn round_spread_preserves_expired_committee_slot_verdict() {
        let result = validate_signed_commit_at(Role::Committee, 32, 420_000, 1, Some(1), 1);
        assert_validation_error(
            result,
            |failure| matches!(failure, LateSlotMessage { .. }),
            "LateSlotMessage precedes round spread",
        );
    }

    // ---------------------------------------------------------------------
    // validate_ssv_message tests
    // ---------------------------------------------------------------------

    #[test]
    fn test_validate_ssv_message_consensus_success() {
        // Generate a key pair
        let (_private_key, public_key) = generate_test_key_pair();
        let (private_key2, public_key2) = generate_test_key_pair();
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let map = create_operator_pub_keys(
            committee_info.committee_members.clone(),
            vec![public_key, public_key2],
        );

        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message,
            vec![OperatorId(2)],
            vec![],
            vec![private_key2],
        );

        let now = SystemTime::now();
        let slot_duration = Duration::from_secs(1);
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(1),
        );
        slot_clock.advance_slot();
        slot_clock.advance_time(slot_duration);

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Committee,
            received_from: test_peer(),
            received_at: now + slot_duration,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let expected_duty_count = 5;
        let result = validate_ssv_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: expected_duty_count,
                ..Default::default()
            }),
        );

        assert_qbft_message_accepted(result, "Expected successful validation");
    }

    /// A signer outside the committee must be rejected before it creates duty state.
    #[test]
    fn test_signer_not_in_committee_rejected_before_duty_state() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        // Current slot, so without the membership check the message reaches the duty-state checks.
        let qbft_message = QbftMessageBuilder::new(Role::Committee, QbftMessageType::Prepare)
            .with_height(0)
            .build();
        let signed_msg =
            create_signed_consensus_message(qbft_message, vec![OperatorId(999)], vec![], vec![]);

        let now = SystemTime::now();
        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Committee,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock: ManualSlotClock::new(
                Slot::new(0),
                now.duration_since(UNIX_EPOCH).unwrap(),
                Duration::from_secs(12),
            ),
            operator_pub_keys: &HashMap::new(),
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let mut duty_state = DutyState::new(64);
        let result = validate_ssv_message(
            validation_context,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::SignerNotInCommittee),
            "SignerNotInCommittee",
        );
        assert!(!duty_state.has_operators());
    }

    #[test]
    fn test_early_message_fails_validation() {
        // Generate a key pair
        let (private_key, _) = generate_test_key_pair();
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message,
            vec![OperatorId(2)],
            vec![],
            vec![private_key],
        );

        // Set up slot clock where current time is before slot start time (message too early)
        let now = SystemTime::now();
        let slot_duration = Duration::from_secs(2);
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            // Slot 1 starts in 2 seconds from now
            now.duration_since(UNIX_EPOCH).unwrap(),
            slot_duration,
        );
        // One nanosecond beyond the early-arrival bound for slot 1, during slot 0
        let received_at = now + slot_duration
            - (crate::CLOCK_ERROR_TOLERANCE + crate::EARLY_MESSAGE_MARGIN)
            - Duration::from_nanos(1);

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Committee,
            received_from: test_peer(),
            received_at,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &HashMap::new(),
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let result = validate_ssv_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, EarlySlotMessage { got: _ }),
            "EarlySlotMessage",
        );
    }

    #[test]
    fn test_early_message_within_margin_accepted() {
        // Arrange: the slot-1 leader's proposal from a sender whose clock runs fast
        // (ssvlabs/ssv#3026), received before slot 1 starts.
        const FAST_SENDER_EARLINESS: Duration = Duration::from_millis(150);
        let (leader_key, leader_public_key) = generate_test_key_pair();
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let map = HashMap::from([(OperatorId(2), leader_public_key)]);
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message,
            vec![OperatorId(2)],
            vec![],
            vec![leader_key],
        );

        let now = SystemTime::now();
        let slot_duration = Duration::from_secs(1);
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            now.duration_since(UNIX_EPOCH).unwrap(),
            slot_duration,
        );
        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Committee,
            received_from: test_peer(),
            received_at: now + slot_duration - FAST_SENDER_EARLINESS,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        // Act
        let result = validate_ssv_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert
        assert_qbft_message_accepted(result, "QBFT message received just before its slot");
    }

    #[test]
    fn test_late_message_fails_validation() {
        // Generate a key pair
        let (private_key, _) = generate_test_key_pair();
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let qbft_message =
            QbftMessageBuilder::new(Role::Proposer, QbftMessageType::Proposal).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message,
            vec![OperatorId(2)],
            vec![],
            vec![private_key],
        );

        let now = SystemTime::now();
        let slot_duration = Duration::from_secs(1);
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            now.duration_since(UNIX_EPOCH).unwrap(),
            slot_duration,
        );

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Proposer, // Proposer role has TTL = 1 + LATE_SLOT_ALLOWANCE + LATE_MESSAGE_MARGIN. To be late for slot 1, we need to add more 2 seconds (2 * slot duration).
            received_from: test_peer(),
            received_at: now
                .checked_add(Duration::from_secs(1 + LATE_SLOT_ALLOWANCE + 2))
                .unwrap()
                .checked_add(LATE_MESSAGE_MARGIN)
                .unwrap(),
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &HashMap::new(),
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let result = validate_ssv_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, LateSlotMessage { got: _ }),
            "LateSlotMessage",
        );
    }

    #[test]
    fn test_validate_ssv_message_invalid_consensus_data() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        // Create invalid consensus message data
        let msg_id = create_message_id_for_test(Role::Committee);
        let invalid_data = vec![0xDE, 0xAD, 0xBE, 0xEF]; // Not valid QBFT data
        let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id, invalid_data)
            .expect("SSVMessage should be created");
        let signed_msg = SignedSSVMessage::new(
            vec![[0xAA; RSA_SIGNATURE_SIZE]],
            vec![OperatorId(1)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        let public_keys = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), public_keys);

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Committee,
            received_from: test_peer(),
            received_at: SystemTime::now(),
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock: ManualSlotClock::new(
                Slot::new(0),
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap(),
                Duration::from_secs(1),
            ),
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let result = validate_ssv_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::UndecodableMessageData(_)),
            "UndecodableMessageData",
        );
    }

    // ---------------------------------------------------------------------
    // Consensus message semantic validation tests
    // ---------------------------------------------------------------------

    #[test]
    fn test_successful_validation_of_consensus_message_with_single_signer() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Prepare).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert!(
            result.is_ok(),
            "Expected a single-signer Prepare consensus message to validate successfully"
        );
    }

    #[test]
    fn test_consensus_message_with_multiple_signers_but_not_commit() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        // Multiple signers are only allowed for Commit messages.
        let signers = vec![OperatorId(1), OperatorId(2), OperatorId(3)];
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Prepare).build();
        let signed_msg =
            create_signed_consensus_message(qbft_message.clone(), signers.clone(), vec![], vec![]);

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::NonDecidedWithMultipleSigners { got, want } if *got == signers.len() && *want == SINGLE_NODE_COMMITTEE),
            "NonDecidedWithMultipleSigners",
        );
    }

    #[test]
    fn test_consensus_message_with_multiple_signers_commit_but_not_enough_signers_for_quorum() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        // For Commit messages with multiple signers, the count must be >= quorum size.
        let signers = vec![OperatorId(1), OperatorId(2)]; // Quorum requires at least 3 for a committee of 4.
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit).build();
        let signed_msg =
            create_signed_consensus_message(qbft_message.clone(), signers.clone(), vec![], vec![]);

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::DecidedNotEnoughSigners { got, want } if *got == signers.len() && *want == FOUR_NODE_COMMITTEE - 1),
            "DecidedNotEnoughSigners",
        );
    }

    #[test]
    fn test_consensus_message_full_data_mismatched_root_hash() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        let full_data = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            full_data,
            vec![],
        );

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::PrepareOrCommitWithFullData),
            "PrepareOrCommitWithFullData",
        );
    }

    #[test]
    fn test_consensus_message_zero_round_fails() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        let qbft_message = QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal)
            .with_round(0)
            .build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::ZeroRound),
            "ZeroRound",
        );
    }

    #[test]
    fn test_consensus_message_round_too_high() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        let qbft_message = QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal)
            .with_round(13) // Too high (max is 12)
            .build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::RoundTooHigh),
            "RoundTooHigh",
        );
    }

    /// A proposer consensus message above the round 2 cap is rejected.
    #[test]
    fn test_proposer_consensus_message_round_three_too_high() {
        // Create proposer QBFT message with round 3 (exceeds round 2 cap).
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);
        let qbft_message = QbftMessageBuilder::new(Role::Proposer, QbftMessageType::Prepare)
            .with_round(3)
            .build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        // Validate consensus message.
        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        // Should reject with RoundTooHigh error.
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::RoundTooHigh),
            "RoundTooHigh",
        );
    }

    /// A proposer consensus message at the round 2 cap is still accepted.
    #[test]
    fn test_proposer_consensus_message_round_two_accepted() {
        // Create a proposer QBFT message with round 2 (at the cap boundary).
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);
        let qbft_message = QbftMessageBuilder::new(Role::Proposer, QbftMessageType::Prepare)
            .with_round(2)
            .build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        // Validate consensus message.
        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        // Expect successful validation (round 2 is the maximum allowed).
        assert!(
            result.is_ok(),
            "Proposer consensus message at round 2 cap should validate successfully, got: {result:?}"
        );
    }

    #[test]
    fn test_consensus_message_mismatched_identifier() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        // Create message with mismatched identifier
        let msg_id_a = create_message_id_for_test(Role::Committee);
        let msg_id_b = create_message_id_for_test(Role::Proposer);

        let qbft_msg = QbftMessage {
            qbft_message_type: QbftMessageType::Proposal,
            height: 1,
            round: 1,
            identifier: (&msg_id_b).into(), // Mismatched ID
            root: Hash256::from([0u8; 32]),
            data_round: 1,
            round_change_justification: VariableList::empty(),
            prepare_justification: VariableList::empty(),
        };

        let qbft_bytes = qbft_msg.as_ssz_bytes();
        let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id_a, qbft_bytes)
            .expect("SSVMessage should be created");
        let signed_msg = SignedSSVMessage::new(
            vec![[0xAA; RSA_SIGNATURE_SIZE]],
            vec![OperatorId(42)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_msg, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::MismatchedIdentifier { got: _, want: _ }
                )
            },
            "MismatchedIdentifier",
        );
    }

    #[test]
    fn test_consensus_message_for_non_consensus_role() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        // Every non-QBFT role must reject consensus messages, including
        // PTCAttester and ProposerPreferences (both leaderless,
        // no QBFT round).
        for role in [
            Role::ValidatorRegistration,
            Role::VoluntaryExit,
            Role::PTCAttester,
            Role::ProposerPreferences,
        ] {
            let msg_id = create_message_id_for_test(role);
            let qbft_message = QbftMessageBuilder::new(role, QbftMessageType::Proposal)
                .with_identifier(msg_id.clone())
                .build();

            let qbft_bytes = qbft_message.as_ssz_bytes();
            let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id, qbft_bytes)
                .expect("SSVMessage should be created");
            let signed_msg = SignedSSVMessage::new(
                vec![[0xAA; RSA_SIGNATURE_SIZE]],
                vec![OperatorId(1)],
                ssv_msg,
                vec![],
            )
            .expect("SignedSSVMessage should be created");

            let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

            let result = validate_consensus_message_semantics(
                &signed_msg,
                &qbft_message,
                &committee_info,
                &map,
            );

            assert_validation_error(
                result,
                |failure| matches!(failure, ValidationFailure::UnexpectedConsensusMessage),
                &format!("UnexpectedConsensusMessage ({role:?})"),
            );
        }
    }

    #[test]
    fn test_prepare_justifications_with_non_proposal_message() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        // Create dummy justification
        let dummy_justification = {
            let dummy_qbft =
                QbftMessageBuilder::new(Role::Committee, QbftMessageType::Prepare).build();
            create_signed_consensus_message(dummy_qbft, vec![OperatorId(1)], vec![], vec![])
        };

        let qbft_message = QbftMessageBuilder::new(Role::Committee, QbftMessageType::Prepare)
            .with_prepare_justification(vec![dummy_justification])
            .build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::UnexpectedPrepareJustifications),
            "UnexpectedPrepareJustifications",
        );
    }

    #[test]
    fn test_round_change_justifications_with_non_proposal_or_roundchange() {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        // Create dummy justification
        let dummy_justification = {
            let dummy_qbft =
                QbftMessageBuilder::new(Role::Committee, QbftMessageType::RoundChange).build();
            create_signed_consensus_message(dummy_qbft, vec![OperatorId(1)], vec![], vec![])
        };

        let qbft_message = QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit)
            .with_round_change_justification(vec![dummy_justification])
            .build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::UnexpectedRoundChangeJustifications
                )
            },
            "UnexpectedRoundChangeJustifications",
        );
    }

    #[test]
    fn test_consensus_message_multiple_signers_commit_with_full_data_and_invalid_hash() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        // Create a full commit message with quorum signers
        let signers = vec![OperatorId(1), OperatorId(2), OperatorId(3)]; // 3 signers meets quorum for committee of 4
        let full_data = vec![0xFF; 16]; // Some sample full data

        // Root hash doesn't match the actual hash of full_data
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            signers.clone(),
            full_data,
            vec![],
        );

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::InvalidHash),
            "InvalidHash",
        );
    }

    #[test]
    fn test_full_commit_with_matching_hash() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        // Create some data that we'll hash
        let full_data = vec![0xAA, 0xBB, 0xCC, 0xDD];

        // Hash the data to create the root
        let root = hash_data(&full_data);

        // Create a message with the correct root hash
        let signers = vec![OperatorId(1), OperatorId(2), OperatorId(3)]; // 3 signers meets quorum for committee of 4
        let mut qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit).build();

        // Convert the [u8; 32] hash to Hash256
        qbft_message.root = Hash256::from(root);

        let signed_msg =
            create_signed_consensus_message(qbft_message.clone(), signers, full_data, vec![]);

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let result =
            validate_consensus_message_semantics(&signed_msg, &qbft_message, &committee_info, &map);

        assert!(
            result.is_ok(),
            "Expected successful validation with correct hash"
        );
    }

    // ---------------------------------------------------------------------
    // Per-role full-data limit tests
    // ---------------------------------------------------------------------

    // go-ssv #3244 caps, written as literals so a drift from Go fails here.
    const COMMITTEE_FULL_DATA_LIMIT: usize = 120;
    const AGGREGATOR_FULL_DATA_LIMIT: usize = 131_644;
    const SYNC_COMMITTEE_FULL_DATA_LIMIT: usize = 3_608;
    const ROLE_FULL_DATA_LIMITS: [(Role, usize); 3] = [
        (Role::Committee, COMMITTEE_FULL_DATA_LIMIT),
        (Role::Aggregator, AGGREGATOR_FULL_DATA_LIMIT),
        (Role::SyncCommittee, SYNC_COMMITTEE_FULL_DATA_LIMIT),
    ];

    /// Runs the semantic validator on a single-signer `msg_type` message for `role` carrying
    /// `full_data_len` bytes. Without `root_matches`, the root stays zero, so a message that
    /// reaches the hash check fails with `InvalidHash`.
    fn validate_with_full_data(
        role: Role,
        msg_type: QbftMessageType,
        full_data_len: usize,
        root_matches: bool,
    ) -> Result<(), ValidationFailure> {
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);
        let full_data = vec![0xAB; full_data_len];
        let mut qbft_message = QbftMessageBuilder::new(role, msg_type).build();
        if root_matches {
            qbft_message.root = Hash256::from(hash_data(&full_data));
        }
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            full_data,
            vec![],
        );

        validate_consensus_message_semantics(
            &signed_msg,
            &qbft_message,
            &committee_info,
            &HashMap::new(),
        )
    }

    #[test]
    fn test_full_data_at_role_limit_accepted() {
        for (role, limit) in ROLE_FULL_DATA_LIMITS {
            let result = validate_with_full_data(role, QbftMessageType::Proposal, limit, true);

            assert_eq!(result, Ok(()), "{role:?} at its limit");
        }
    }

    /// One byte over the cap is Ignore-class. The size rule runs before the hash rule, since the
    /// zero root would otherwise yield `InvalidHash`.
    #[test]
    fn test_full_data_one_over_role_limit_ignored_before_hash_check() {
        for (role, limit) in ROLE_FULL_DATA_LIMITS {
            let over = limit + 1;

            let result = validate_with_full_data(role, QbftMessageType::Proposal, over, false);

            let failure = result.expect_err("full data one byte over the role limit must fail");
            assert_eq!(
                failure,
                ValidationFailure::FullDataTooBigForRole {
                    role,
                    got: over,
                    max: limit,
                }
            );
            assert_eq!(
                MessageAcceptance::from(&failure),
                MessageAcceptance::Ignore,
                "{role:?}"
            );
        }
    }

    #[test]
    fn test_oversized_commit_checks_quorum_before_full_data_limit() {
        let committee = create_committee_info(FOUR_NODE_COMMITTEE);
        let full_data = vec![0xAB; COMMITTEE_FULL_DATA_LIMIT + 1];
        let mut commit = QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit).build();
        commit.root = Hash256::from(hash_data(&full_data));

        for (signer_count, expected_failure, expected_verdict) in [
            (
                2,
                ValidationFailure::DecidedNotEnoughSigners { got: 2, want: 3 },
                MessageAcceptance::Reject,
            ),
            (
                3,
                ValidationFailure::FullDataTooBigForRole {
                    role: Role::Committee,
                    got: full_data.len(),
                    max: COMMITTEE_FULL_DATA_LIMIT,
                },
                MessageAcceptance::Ignore,
            ),
        ] {
            let signers = committee
                .committee_members
                .iter()
                .take(signer_count)
                .copied()
                .collect();
            let signed_msg =
                create_signed_consensus_message(commit.clone(), signers, full_data.clone(), vec![]);

            let failure = validate_consensus_message_semantics(
                &signed_msg,
                &commit,
                &committee,
                &HashMap::new(),
            )
            .expect_err("an oversized committee commit must fail");

            assert_eq!(failure, expected_failure, "{signer_count} signers");
            assert_eq!(
                MessageAcceptance::from(&failure),
                expected_verdict,
                "{signer_count} signers"
            );
        }
    }

    /// Single-signer Prepare and Commit carrying full data keep their Reject verdict, even when
    /// the payload also exceeds the role limit.
    #[test]
    fn test_prepare_or_commit_with_oversized_full_data_rejected() {
        for (role, limit) in ROLE_FULL_DATA_LIMITS {
            for msg_type in [QbftMessageType::Prepare, QbftMessageType::Commit] {
                let result = validate_with_full_data(role, msg_type, limit + 1, false);

                assert_eq!(
                    result,
                    Err(ValidationFailure::PrepareOrCommitWithFullData),
                    "{role:?} {msg_type:?}"
                );
            }
        }
    }

    /// A non-QBFT role's consensus message is rejected before any full-data rule runs, so neither
    /// the oversized payload nor the zero root decides the verdict.
    #[test]
    fn test_non_qbft_role_rejected_before_full_data_checks() {
        for role in [
            Role::ValidatorRegistration,
            Role::VoluntaryExit,
            Role::PTCAttester,
            Role::ProposerPreferences,
        ] {
            let result = validate_with_full_data(
                role,
                QbftMessageType::Proposal,
                AGGREGATOR_FULL_DATA_LIMIT + 1,
                false,
            );

            assert_eq!(
                result,
                Err(ValidationFailure::UnexpectedConsensusMessage),
                "{role:?}"
            );
        }
    }

    /// Proposer and AggregatorCommittee have no role cap. The `SignedSSVMessage` container owns
    /// their limit, so a payload above the legacy Aggregator cap still passes.
    #[test]
    fn test_proposer_and_aggregator_committee_have_no_full_data_role_limit() {
        for role in [Role::Proposer, Role::AggregatorCommittee] {
            let result = validate_with_full_data(
                role,
                QbftMessageType::Proposal,
                AGGREGATOR_FULL_DATA_LIMIT + 1,
                true,
            );

            assert_eq!(result, Ok(()), "{role:?}");
        }
    }

    #[test]
    fn test_round_robin_proposer_alan_fork() {
        let mut committee: IndexSet<OperatorId> = vec![OperatorId(1), OperatorId(2), OperatorId(3)]
            .into_iter()
            .collect();
        let slots_per_epoch = 32;
        // Alan fork: eth_epoch is not included in calculation
        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");

        // Test basic round robin at height 0
        assert_eq!(
            round_robin_proposer(
                0,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(1)
        );
        assert_eq!(
            round_robin_proposer(
                0,
                (FIRST_ROUND + 1).into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(2)
        );
        assert_eq!(
            round_robin_proposer(
                0,
                (FIRST_ROUND + 2).into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(3)
        );
        assert_eq!(
            round_robin_proposer(
                0,
                (FIRST_ROUND + 3).into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(1)
        );

        // Test with different heights within same epoch
        assert_eq!(
            round_robin_proposer(
                1,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(2)
        );
        assert_eq!(
            round_robin_proposer(
                2,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(3)
        );

        // Test epoch boundaries (without epoch shift in Alan fork)
        assert_eq!(
            round_robin_proposer(
                31,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(2) // last slot of epoch 0
        );
        assert_eq!(
            round_robin_proposer(
                32,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(3) // first slot of epoch 1 (no epoch shift in Alan)
        );
        assert_eq!(
            round_robin_proposer(
                64,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(2) // first slot of epoch 2 (no epoch shift in Alan)
        );
    }

    #[test]
    fn test_round_robin_proposer_boole_fork() {
        let mut committee: IndexSet<OperatorId> = vec![OperatorId(1), OperatorId(2), OperatorId(3)]
            .into_iter()
            .collect();
        let slots_per_epoch = 32;
        // Boole fork: eth_epoch IS included in calculation
        let fork_schedule = ForkSchedule::new(Fork::Boole, DomainType::default(), "testing"); // Boole active from epoch 0

        // Test basic round robin at height 0, epoch 0
        // index = (0 + 1 - 1 + 0) % 3 = 0 -> OperatorId(1)
        assert_eq!(
            round_robin_proposer(
                0,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(1)
        );

        // Test epoch boundaries WITH epoch shift in Boole fork
        // Slot 31, epoch 0: index = (31 + 1 - 1 + 0) % 3 = 31 % 3 = 1 -> OperatorId(2)
        assert_eq!(
            round_robin_proposer(
                31,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(2)
        );

        // Slot 32, epoch 1: index = (32 + 1 - 1 + 1) % 3 = 33 % 3 = 0 -> OperatorId(1)
        assert_eq!(
            round_robin_proposer(
                32,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(1)
        );

        // Slot 64, epoch 2: index = (64 + 1 - 1 + 2) % 3 = 66 % 3 = 0 -> OperatorId(1)
        assert_eq!(
            round_robin_proposer(
                64,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(1)
        );

        // Slot 65, epoch 2: index = (65 + 1 - 1 + 2) % 3 = 67 % 3 = 1 -> OperatorId(2)
        assert_eq!(
            round_robin_proposer(
                65,
                FIRST_ROUND.into(),
                &mut committee,
                slots_per_epoch,
                &fork_schedule
            )
            .unwrap(),
            OperatorId(2)
        );
    }

    #[test]
    fn test_current_estimated_round() {
        // Test early rounds (quick timeout)
        assert_eq!(current_estimated_round(Duration::from_secs(0)), 1.into());
        assert_eq!(
            current_estimated_round(Duration::from_millis(1999)),
            1.into()
        );
        assert_eq!(current_estimated_round(Duration::from_secs(2)), 2.into());
        assert_eq!(
            current_estimated_round(Duration::from_millis(3999)),
            2.into()
        );

        // Test transition from quick to slow rounds
        // Fix: Calculate the quick phase duration directly
        let quick_phase_time =
            Duration::from_millis(QUICK_TIMEOUT.as_millis() as u64 * QUICK_TIMEOUT_THRESHOLD);

        assert_eq!(
            current_estimated_round(quick_phase_time - Duration::from_millis(1)),
            QUICK_TIMEOUT_THRESHOLD.into()
        );
        assert_eq!(
            current_estimated_round(quick_phase_time),
            (QUICK_TIMEOUT_THRESHOLD + 1).into()
        );

        // Test slow rounds
        assert_eq!(
            current_estimated_round(quick_phase_time + SLOW_TIMEOUT - Duration::from_millis(1)),
            (QUICK_TIMEOUT_THRESHOLD + 1).into()
        );
        assert_eq!(
            current_estimated_round(quick_phase_time + SLOW_TIMEOUT),
            (QUICK_TIMEOUT_THRESHOLD + 2).into()
        );
    }

    // ---------------------------------------------------------------------
    // Signature verification tests
    // ---------------------------------------------------------------------

    use fork::ForkSchedule;
    use openssl::{pkey::PKey, rsa::Rsa, sign::Signer};
    use slot_clock::ManualSlotClock;
    use types::Epoch;

    use crate::{
        ValidationFailure::{EarlySlotMessage, LateSlotMessage},
        tests::{
            MockDutiesProvider, QbftMessageBuilder, create_message_id_for_test,
            create_signed_consensus_message, spec_with_gloas,
        },
    };

    #[test]
    fn test_verify_message_signatures_success() {
        // Generate a key pair
        let (private_key, public_key) = generate_test_key_pair();

        // Create a message
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();
        let msg_id = create_message_id_for_test(Role::Committee);
        let qbft_bytes = qbft_message.as_ssz_bytes();
        let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id, qbft_bytes)
            .expect("SSVMessage should be created");

        // Sign the message
        let p_key = PKey::from_rsa(private_key).expect("Failed to create PKey");
        let mut signer =
            Signer::new(MessageDigest::sha256(), &p_key).expect("Failed to create signer");
        signer
            .update(&ssv_msg.as_ssz_bytes())
            .expect("Failed to update signer");
        let signature = signer.sign_to_vec().expect("Failed to create signature");

        // Pad signature to RSA_SIGNATURE_SIZE if needed
        let padded_signature = if signature.len() < RSA_SIGNATURE_SIZE {
            let mut padded = [0; RSA_SIGNATURE_SIZE];
            padded[..signature.len()].copy_from_slice(&signature);
            padded
        } else {
            signature
                .try_into()
                .expect("Signature should not be longer than RSA_SIGNATURE_SIZE bytes")
        };

        // Create signed message
        let signed_msg =
            SignedSSVMessage::new(vec![padded_signature], vec![OperatorId(1)], ssv_msg, vec![])
                .expect("SignedSSVMessage should be created");

        let mut committee = IndexSet::new();
        committee.insert(OperatorId(1));
        let map = create_operator_pub_keys(committee, vec![public_key]);

        // Verify signatures
        let result = verify_message_signatures(&signed_msg, &map);
        assert!(result.is_ok(), "Expected successful signature verification");
    }

    #[test]
    fn test_verify_message_signatures_count_mismatch() {
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message,
            vec![OperatorId(1), OperatorId(2)],
            vec![],
            vec![],
        );

        // Provide only one key when we have two signatures
        let rsa_keys = generate_random_rsa_public_keys(1);

        let mut committee = IndexSet::new();
        committee.insert(OperatorId(1));
        committee.insert(OperatorId(2));
        let map = create_operator_pub_keys(committee, rsa_keys);

        let result = verify_message_signatures(&signed_msg, &map);

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::OperatorNotFound {
                        operator_id: OperatorId(2)
                    }
                )
            },
            "SignatureVerificationFailed: count mismatch",
        );
    }

    #[test]
    fn test_verify_message_signatures_invalid_signature() {
        // Generate a key pair
        let (_, public_key) = generate_test_key_pair();

        // Create a message
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();
        let msg_id = create_message_id_for_test(Role::Committee);
        let qbft_bytes = qbft_message.as_ssz_bytes();
        let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id, qbft_bytes)
            .expect("SSVMessage should be created");

        // Create an invalid signature (just random bytes)
        let invalid_signature = [0xBB; RSA_SIGNATURE_SIZE];

        // Create signed message with invalid signature
        let signed_msg = SignedSSVMessage::new(
            vec![invalid_signature],
            vec![OperatorId(1)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        let mut committee = IndexSet::new();
        committee.insert(OperatorId(1));
        let map = create_operator_pub_keys(committee, vec![public_key]);

        // Verify should fail
        let result = verify_message_signatures(&signed_msg, &map);

        assert!(result.is_err(), "Expected signature verification to fail");
        assert_validation_error(
            result,
            |failure| {
                if let ValidationFailure::SignatureVerificationFailed { reason } = failure {
                    reason.contains("Signature verification failed")
                } else {
                    false
                }
            },
            "SignatureVerificationFailed: invalid signature",
        );
    }

    #[test]
    fn test_verify_message_signatures_pkey_creation_error() {
        let qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();
        let signed_msg =
            create_signed_consensus_message(qbft_message, vec![OperatorId(1)], vec![], vec![]);

        // Create an invalid RSA key that will fail when creating PKey
        let invalid_rsa = Rsa::generate(512).expect("Failed to generate RSA key");
        let invalid_key = Rsa::from_public_components(
            invalid_rsa.n().to_owned().unwrap(),
            // Using n as e will make the key invalid
            invalid_rsa.n().to_owned().unwrap(),
        )
        .expect("Failed to create invalid key");

        let mut committee = IndexSet::new();
        committee.insert(OperatorId(1));
        let map = create_operator_pub_keys(committee, vec![invalid_key]);

        let result = verify_message_signatures(&signed_msg, &map);

        assert!(result.is_err(), "Expected PKey creation to fail");
    }

    #[test]
    fn test_aggregator_committee_skips_height_advancement_check() {
        // Test that AggregatorCommittee role skips the height advancement check
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        // Create a consensus message for height 1
        let qbft_message =
            QbftMessageBuilder::new(Role::AggregatorCommittee, QbftMessageType::Prepare).build();
        // Note: height defaults to 1 in QbftMessageBuilder
        let signed_msg = create_signed_consensus_message(
            qbft_message.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![private_key],
        );

        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(1), // Current slot is 1 (which matches the qbft_message height)
            now.duration_since(UNIX_EPOCH).unwrap(), // Slot 1 starts now
            Duration::from_secs(12),
        );

        // Create fork schedule with Boole at epoch 0 (active from start)
        let mut fork_epochs = BTreeMap::new();
        fork_epochs.insert(Fork::Alan, (Epoch::new(0), DomainType([0, 0, 0, 42])));
        fork_epochs.insert(Fork::Boole, (Epoch::new(0), DomainType([0, 0, 0, 43])));
        let fork_schedule = Arc::new(
            fork::ForkSchedule::from_fork_configs(fork_epochs, "testing")
                .expect("test fork schedule creation should succeed"),
        );

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::AggregatorCommittee,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &map,
            fork_schedule,
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        // Create a duty state where the operator has already advanced to slot 10
        let mut duty_state = DutyState::new(64);
        // Process a dummy consensus message for slot 10 to advance the operator's max_slot
        let mut dummy_qbft =
            QbftMessageBuilder::new(Role::AggregatorCommittee, QbftMessageType::Prepare).build();
        dummy_qbft.height = 10; // Set height after building
        let dummy_signed_msg = create_signed_consensus_message(
            dummy_qbft.clone(),
            vec![OperatorId(1)],
            vec![],
            vec![],
        );
        duty_state.update_for_consensus_message(&dummy_signed_msg, &dummy_qbft, Some(test_peer()));

        // Now validate a consensus message for height 1 (which is "old")
        let result = validate_qbft_message_by_duty_logic(
            &validation_context,
            &qbft_message,
            &mut duty_state,
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Should succeed because AggregatorCommittee skips the height advancement check
        assert!(
            result.is_ok(),
            "Expected AggregatorCommittee to skip height advancement check, but got: {:?}",
            result
        );

        // Now test with a non-committee role to verify the check is still active for other roles
        let validation_context_proposer = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Proposer, // Proposer role should NOT skip the check
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock: validation_context.slot_clock.clone(),
            operator_pub_keys: &map,
            fork_schedule: validation_context.fork_schedule.clone(),
            spec: validation_context.spec.clone(),
        };

        let result = validate_qbft_message_by_duty_logic(
            &validation_context_proposer,
            &qbft_message,
            &mut duty_state,
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Should fail for non-committee roles
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::SlotAlreadyAdvanced { .. }),
            "SlotAlreadyAdvanced",
        );
    }

    #[test]
    fn test_duty_limit_voluntary_exit() {
        // Create a mock SlotClock implementation
        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(100),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(1),
        );

        // Create a validator public key to test with
        let validator_pubkey = PublicKeyBytes::empty();

        // Create a message ID with the validator as duty executor
        let msg_id = MessageId::new(
            &DomainType([0, 0, 0, 1]),
            Role::VoluntaryExit,
            &DutyExecutor::Validator(validator_pubkey),
        );

        // Create an SSV message with this message ID
        let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id, vec![1, 2, 3])
            .expect("SSVMessage should be created");

        // Create a signed SSV message
        let signed_msg = SignedSSVMessage::new(
            vec![[0xAA; RSA_SIGNATURE_SIZE]],
            vec![OperatorId(1)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        // Create committee info
        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);

        // Create a mock DutiesProvider that returns a fixed value for voluntary exits
        let expected_duty_count = 5;
        let mock_duties_provider = Arc::new(MockDutiesProvider {
            voluntary_exit_duty_count: expected_duty_count,
            ..Default::default()
        });

        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        // Create the validation context with voluntary exit role
        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::VoluntaryExit,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock: slot_clock.clone(),
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let slot = slot_clock.now().unwrap();

        let result = duty_limit(&validation_context, slot, &[], mock_duties_provider);

        assert_eq!(result, Ok(Some(expected_duty_count)));
    }

    #[test]
    fn test_duty_limit_ptc_attester() {
        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(100),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(1),
        );

        let msg_id = MessageId::new(
            &DomainType([0, 0, 0, 1]),
            Role::PTCAttester,
            &DutyExecutor::Validator(PublicKeyBytes::empty()),
        );
        let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id, vec![1, 2, 3])
            .expect("SSVMessage should be created");
        let signed_msg = SignedSSVMessage::new(
            vec![[0xAA; RSA_SIGNATURE_SIZE]],
            vec![OperatorId(1)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);
        let mock_duties_provider = Arc::new(MockDutiesProvider {
            voluntary_exit_duty_count: 0,
            ..Default::default()
        });
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::PTCAttester,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock: slot_clock.clone(),
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let slot = slot_clock.now().unwrap();

        // PTC is validator-scoped: the duty counter is keyed per-validator, and the
        // limit is a flat 2 (one expected PTC duty per epoch + a one-duty margin),
        // independent of how many indices are passed. In production the validator
        // path always supplies exactly one index.
        let one_validator = vec![ValidatorIndex(0)];
        let result = duty_limit(
            &validation_context,
            slot,
            &one_validator,
            mock_duties_provider.clone(),
        );
        assert_eq!(result, Ok(Some(2)));

        // The cap does not scale with the slice length (guards against the old
        // cluster-wide `min(slots_per_epoch, V)` formula reappearing).
        let many = vec![ValidatorIndex(0); 100];
        let result = duty_limit(&validation_context, slot, &many, mock_duties_provider);
        assert_eq!(result, Ok(Some(2)));
    }

    #[test]
    fn test_duty_limit_proposer_preferences() {
        // Arrange: ProposerPreferences is validator-scoped and non-QBFT. Unlike the
        // flat-2 per-validator roles, its duty limit is `slots_per_epoch` (a proposer
        // may publish preferences across the whole lookahead window), independent of
        // the validator-index slice length.
        const SLOTS_PER_EPOCH: u64 = 32;

        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(100),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(1),
        );

        let msg_id = MessageId::new(
            &DomainType([0, 0, 0, 1]),
            Role::ProposerPreferences,
            &DutyExecutor::Validator(PublicKeyBytes::empty()),
        );
        let ssv_msg = SSVMessage::new(MsgType::SSVConsensusMsgType, msg_id, vec![1, 2, 3])
            .expect("SSVMessage should be created");
        let signed_msg = SignedSSVMessage::new(
            vec![[0xAA; RSA_SIGNATURE_SIZE]],
            vec![OperatorId(1)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        let committee_info = create_committee_info(SINGLE_NODE_COMMITTEE);
        let mock_duties_provider = Arc::new(MockDutiesProvider {
            voluntary_exit_duty_count: 0,
            ..Default::default()
        });
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), vec![]);

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::ProposerPreferences,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: SLOTS_PER_EPOCH,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock: slot_clock.clone(),
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(),
            spec: Arc::new(types::ChainSpec::mainnet()),
        };

        let slot = slot_clock.now().unwrap();

        // Act: the limit equals `slots_per_epoch` for a single validator index.
        let one_validator = vec![ValidatorIndex(0)];
        let result = duty_limit(
            &validation_context,
            slot,
            &one_validator,
            mock_duties_provider.clone(),
        );

        // Assert
        assert_eq!(result, Ok(Some(SLOTS_PER_EPOCH)));

        // The limit is fixed at `slots_per_epoch` and does not scale with the slice
        // length.
        let many = vec![ValidatorIndex(0); 100];
        let result = duty_limit(&validation_context, slot, &many, mock_duties_provider);
        assert_eq!(result, Ok(Some(SLOTS_PER_EPOCH)));
    }

    /// Builds a signed consensus message for `role` and runs it through the full
    /// `validate_ssv_message` path (including `validate_role_for_fork`) with the
    /// given fork schedule and chain spec, returning the result for the caller
    /// to assert on.
    fn run_role_fork_validation(
        role: Role,
        fork_schedule: Arc<ForkSchedule>,
        spec: Arc<types::ChainSpec>,
    ) -> Result<ValidatedSSVMessage, ValidationFailure> {
        // Arrange: Set up test data and validation context
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        let qbft_message = QbftMessageBuilder::new(role, QbftMessageType::Prepare).build();
        let signed_msg = create_signed_consensus_message(
            qbft_message,
            vec![OperatorId(1)],
            vec![],
            vec![private_key],
        );

        let now = SystemTime::now();
        let slot_duration = Duration::from_secs(12);
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            now.duration_since(UNIX_EPOCH).unwrap(),
            slot_duration,
        );
        slot_clock.advance_slot();
        slot_clock.advance_time(slot_duration);

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role,
            received_from: test_peer(),
            received_at: now + slot_duration,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &map,
            fork_schedule,
            spec,
        };

        // Act: Validate the message
        validate_ssv_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        )
    }

    /// Helper function for testing role validation against fork schedules.
    ///
    /// Tests whether a consensus message for a given role is properly accepted or rejected
    /// based on the fork schedule. Used to verify that deprecated roles (Aggregator and
    /// SyncCommittee) are rejected after the Boole fork but accepted before it.
    fn test_role_fork_validation(role: Role, is_after_boole: bool, should_be_rejected: bool) {
        let fork_schedule = if is_after_boole {
            Arc::new(ForkSchedule::new(
                Fork::Boole,
                DomainType::default(),
                "testing",
            ))
        } else {
            generate_fork_schedule()
        };

        let result =
            run_role_fork_validation(role, fork_schedule, Arc::new(types::ChainSpec::mainnet()));

        // Assert: Verify the expected outcome
        if should_be_rejected {
            assert_validation_error(
                result,
                |failure| {
                    matches!(
                        failure,
                        ValidationFailure::RoleNotActiveAfterFork {
                            role: r,
                            deprecated_since_fork: Fork::Boole,
                            ..
                        } if *r == role
                    )
                },
                &format!("RoleNotActiveAfterFork for {role:?}"),
            );
        } else {
            assert_qbft_message_accepted(
                result,
                &format!("Expected {role:?} to be accepted before Boole fork"),
            );
        }
    }

    #[test]
    fn test_aggregator_consensus_message_rejected_after_boole() {
        test_role_fork_validation(Role::Aggregator, true, true);
    }

    #[test]
    fn test_aggregator_consensus_message_accepted_before_boole() {
        test_role_fork_validation(Role::Aggregator, false, false);
    }

    #[test]
    fn test_sync_committee_consensus_message_accepted_before_boole() {
        test_role_fork_validation(Role::SyncCommittee, false, false);
    }

    #[test]
    fn test_sync_committee_consensus_message_rejected_after_boole() {
        test_role_fork_validation(Role::SyncCommittee, true, true);
    }

    #[test]
    fn test_validator_registration_consensus_message_rejected_after_gloas() {
        // A ValidatorRegistration consensus message with Gloas active at epoch 0
        // (the builder's height of 1 is a slot in epoch 0). The Ethereum fork
        // gate runs before the structural non-QBFT-role check, so the
        // deprecated-role rejection surfaces instead of UnexpectedConsensusMessage.
        let result = run_role_fork_validation(
            Role::ValidatorRegistration,
            generate_fork_schedule(),
            spec_with_gloas(Some(0)),
        );

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::RoleNotActiveAfterEthFork {
                        role: Role::ValidatorRegistration,
                        deprecated_since_fork: types::ForkName::Gloas,
                        ..
                    }
                )
            },
            "RoleNotActiveAfterEthFork (ValidatorRegistration consensus message post-Gloas)",
        );
    }

    // ---------------------------------------------------------------------
    // Peer-aware repeat verdict tests
    // ---------------------------------------------------------------------

    /// Height of the repeated message, the current slot of the test clock.
    const REPEAT_HEIGHT: u64 = 1;
    /// Round-1 leader of `REPEAT_HEIGHT` in the four-operator committee before Boole, so that
    /// the repeated proposal passes the leader check.
    const REPEAT_SIGNER: OperatorId = OperatorId(2);

    /// One correctly signed single-signer message arrives several times through the complete
    /// consensus path, against one `DutyState`. The deliveries differ only in the peer: the
    /// first copy is accepted, a copy from another peer is an honest relay (Ignore), and a
    /// second copy from the peer that delivered the first is that peer's fault (Reject).
    #[test]
    fn test_consensus_message_repeat_verdict_depends_on_delivering_peer() {
        // Arrange: one signer key, committee and clock for every message type.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let operator_pub_keys = HashMap::from([(REPEAT_SIGNER, public_key)]);
        let slot_clock =
            ManualSlotClock::new(Slot::new(0), Duration::ZERO, Duration::from_secs(12));
        slot_clock.set_slot(REPEAT_HEIGHT);
        let received_at = UNIX_EPOCH + slot_clock.now_duration().unwrap();
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());

        for msg_type in [
            QbftMessageType::Proposal,
            QbftMessageType::Prepare,
            QbftMessageType::Commit,
            QbftMessageType::RoundChange,
        ] {
            let message = QbftMessageBuilder::new(Role::Committee, msg_type)
                .with_height(REPEAT_HEIGHT)
                .build();
            let signed_message = create_signed_consensus_message(
                message,
                vec![REPEAT_SIGNER],
                vec![],
                vec![private_key.clone()],
            );
            let mut duty_state = DutyState::new(64);
            let mut deliver = |received_from: PeerId| {
                validate_consensus_message(
                    ValidationContext {
                        signed_ssv_message: &signed_message,
                        committee_info: &committee_info,
                        role: Role::Committee,
                        received_from,
                        received_at,
                        slots_per_epoch: 32,
                        epochs_per_sync_committee_period: 256,
                        sync_committee_size: 512,
                        slot_clock: slot_clock.clone(),
                        operator_pub_keys: &operator_pub_keys,
                        fork_schedule: generate_fork_schedule(),
                        spec: spec_with_gloas(None),
                    },
                    &mut duty_state,
                    Arc::new(MockDutiesProvider::default()),
                )
            };

            // Act
            let first = deliver(peer_a);
            let relayed = deliver(peer_b);
            let relayed_again = deliver(peer_b);
            let repeated = deliver(peer_a);

            // Assert: an ignored relay is not recorded, so relaying twice stays an honest relay.
            assert_qbft_message_accepted(first, &format!("first copy of {msg_type:?}"));
            for relayed in [relayed, relayed_again] {
                assert_validation_error(
                    relayed,
                    |failure| {
                        matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. })
                            && MessageAcceptance::from(failure) == MessageAcceptance::Ignore
                    },
                    &format!("RelayedDuplicateMessage as Ignore ({msg_type:?} from another peer)"),
                );
            }
            assert_validation_error(
                repeated,
                |failure| {
                    matches!(failure, ValidationFailure::DuplicatedMessage { .. })
                        && MessageAcceptance::from(failure) == MessageAcceptance::Reject
                },
                &format!("DuplicatedMessage as Reject ({msg_type:?} from the delivering peer)"),
            );
        }
    }
}
