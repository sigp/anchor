use std::{collections::HashMap, sync::Arc};

use duties_tracker::DutiesProvider;
use slot_clock::SlotClock;
use ssv_types::{
    MAX_SYNC_COMMITTEE_POSITIONS, OperatorId,
    msgid::Role,
    partial_sig::{PartialSignatureKind, PartialSignatureMessages, PartialSignatureMessagesError},
};
use ssz::Decode;
use types::consts::altair::SYNC_COMMITTEE_SUBNET_COUNT;

use crate::{
    ValidatedSSVMessage, ValidationContext, ValidationFailure,
    duty_state::{DutyState, MAX_REQUEST_AUTH_DISTINCT_ROOTS},
    validate_beacon_duty, validate_duty_count, validate_role_for_fork, validate_slot_time,
    verify_single_signer,
};

// Constants for validation rules
const MAX_SIGNATURES_IN_SYNC_COMMITTEE: usize = MAX_SYNC_COMMITTEE_POSITIONS;

pub(crate) fn validate_partial_signature_message(
    validation_context: ValidationContext<impl SlotClock>,
    duty_state: &mut DutyState,
    duty_provider: Arc<impl DutiesProvider>,
) -> Result<ValidatedSSVMessage, ValidationFailure> {
    // Decode message directly to PartialSignatureMessages
    let messages = match PartialSignatureMessages::from_ssz_bytes(
        validation_context.signed_ssv_message.ssv_message().data(),
    ) {
        Ok(msgs) => msgs,
        Err(err) => return Err(ValidationFailure::UndecodableMessageData(err)),
    };

    // Validate role is allowed for the fork active at this slot
    validate_role_for_fork(messages.slot, &validation_context)?;

    // Validate basic semantics
    let signer = validate_partial_signature_message_semantics(&validation_context, &messages)?;

    // SIP-94 §7: allow in-flight pre-fork registrations through the Gloas epoch, then
    // ignore them. The slot-based fork gate and structural rejections take precedence.
    // Retirement deliberately uses the current slot clock rather than `received_at`.
    if validation_context.role == Role::ValidatorRegistration
        && let Some(gloas_epoch) = validation_context.spec.gloas_fork_epoch
        && let Some(current_slot) = validation_context.slot_clock.now()
        && current_slot.epoch(validation_context.slots_per_epoch) > gloas_epoch
    {
        return Err(ValidationFailure::ValidatorRegistrationRetired);
    }

    // Validate duty-specific logic
    validate_partial_sig_messages_by_duty_logic(
        &validation_context,
        &messages,
        duty_state,
        duty_provider,
    )?;

    verify_single_signer(&validation_context, signer)?;

    // Update the duty state with information about this partial signature message
    let signer = validation_context
        .signed_ssv_message
        .operator_ids()
        .first()
        .ok_or(ValidationFailure::NoSigners)?;

    duty_state.update_for_partial_signature(
        &messages,
        signer,
        Some(validation_context.received_from),
    )?;

    Ok(ValidatedSSVMessage::PartialSignatureMessages(messages))
}

fn validate_partial_signature_message_semantics(
    validation_context: &ValidationContext<impl SlotClock>,
    partial_signature_messages: &PartialSignatureMessages,
) -> Result<OperatorId, ValidationFailure> {
    // Rule: Partial Signature message must have 1 signer
    let signers = validation_context.signed_ssv_message.operator_ids();
    if signers.len() != 1 {
        return Err(ValidationFailure::PartialSigOneSigner);
    }

    let signer = signers[0];

    // Rule: Partial signature message must not have full data
    if !validation_context.signed_ssv_message.full_data().is_empty() {
        return Err(ValidationFailure::FullDataNotInConsensusMessage);
    }

    // Rule: Partial signature type must match expected type for role
    if !partial_signature_type_matches_role(
        partial_signature_messages.kind,
        validation_context.role,
    ) {
        return Err(ValidationFailure::PartialSignatureTypeRoleMismatch);
    }

    // Structural validation: empty, internal signer consistency, zero signer.
    let inner_signer = partial_signature_messages.validate().map_err(|e| match e {
        PartialSignatureMessagesError::Empty => ValidationFailure::NoPartialSignatureMessages,
        PartialSignatureMessagesError::InconsistentSigners => {
            ValidationFailure::InconsistentSigners
        }
        PartialSignatureMessagesError::ZeroSigner => ValidationFailure::ZeroSigner,
    })?;

    // Rule: Partial signature signer must match the signed message's signer.
    if inner_signer != signer {
        return Err(ValidationFailure::InconsistentSigners);
    }

    // Multi-entry validator packets must name one validator, independently of the local
    // membership view. Check this before metadata-dependent index validation.
    let same_validator =
        is_request_auth_batch_role_kind(validation_context.role, partial_signature_messages.kind)
            || is_gloas_proposer_post(validation_context, partial_signature_messages);
    if same_validator
        && partial_signature_messages.messages.iter().any(|message| {
            message.validator_index != partial_signature_messages.messages[0].validator_index
        })
    {
        return Err(ValidationFailure::InconsistentValidatorIndices);
    }

    // Validate validator indices for non-committee duties
    for message in &partial_signature_messages.messages {
        // Rule: (only for Validator duties) Validator index must match with validatorPK
        // For Committee duties (Committee and AggregatorCommittee), we don't assume that
        // operators are synced on the validators set, so we skip this check.
        // This allows batched messages to contain validators from multiple operators' committees.
        if !validation_context.role.is_committee_role()
            && !validation_context
                .committee_info
                .validator_indices
                .is_empty()
            && !validation_context
                .committee_info
                .validator_indices
                .contains(&message.validator_index)
        {
            return Err(ValidationFailure::ValidatorIndexMismatch);
        }
    }

    Ok(signer)
}

fn partial_signature_type_matches_role(kind: PartialSignatureKind, role: Role) -> bool {
    match role {
        Role::Committee => kind == PartialSignatureKind::PostConsensus,
        Role::PTCAttester => kind == PartialSignatureKind::PTCAttester,
        Role::ProposerPreferences => {
            kind == PartialSignatureKind::ProposerPreferences
                || kind == PartialSignatureKind::RequestAuth
        }
        Role::Aggregator => {
            kind == PartialSignatureKind::PostConsensus
                || kind == PartialSignatureKind::SelectionProofPartialSig
        }
        Role::Proposer => {
            kind == PartialSignatureKind::PostConsensus
                || kind == PartialSignatureKind::RandaoPartialSig
        }
        Role::SyncCommittee => {
            kind == PartialSignatureKind::PostConsensus
                || kind == PartialSignatureKind::ContributionProofs
        }
        Role::ValidatorRegistration => kind == PartialSignatureKind::ValidatorRegistration,
        Role::VoluntaryExit => kind == PartialSignatureKind::VoluntaryExit,
        Role::AggregatorCommittee => {
            kind == PartialSignatureKind::PostConsensus
                || kind == PartialSignatureKind::AggregatorCommitteePartialSig
        }
    }
}

/// Builder authorization packets contain one entry per configured builder.
fn is_request_auth_batch_role_kind(role: Role, kind: PartialSignatureKind) -> bool {
    role == Role::ProposerPreferences && kind == PartialSignatureKind::RequestAuth
}

fn is_gloas_proposer_post(
    context: &ValidationContext<impl SlotClock>,
    messages: &PartialSignatureMessages,
) -> bool {
    context.role == Role::Proposer
        && messages.kind == PartialSignatureKind::PostConsensus
        && context
            .spec
            .fork_name_at_epoch(messages.slot.epoch(context.slots_per_epoch))
            .gloas_enabled()
}

/// Validates partial signature messages based on duty logic.
fn validate_partial_sig_messages_by_duty_logic(
    validation_context: &ValidationContext<impl SlotClock>,
    partial_signature_messages: &PartialSignatureMessages,
    duty_state: &mut DutyState,
    duty_provider: Arc<impl DutiesProvider>,
) -> Result<(), ValidationFailure> {
    let role = validation_context.role;
    let message_slot = partial_signature_messages.slot;
    let signed_message = validation_context.signed_ssv_message;

    // Get the operator ID (signer)
    let signer = signed_message
        .operator_ids()
        .first()
        .ok_or(ValidationFailure::NoSigners)?;

    // Get duty state for this signer
    let operator_state = duty_state.get_or_create_operator(signer);

    // Rule: Slot must not be "old" - a monotonic-slot signer must not have already advanced to a
    // later slot. Committee roles (batched, slot-keyed) and ProposerPreferences (holds its whole
    // proposal-slot lookahead concurrently, so a lower slot is a concurrent duty, not a stale one)
    // are exempt; their replay bound is the earliness/lateness window instead.
    if role.monotonic_slot_role() {
        let max_slot = operator_state.max_slot();
        if max_slot.as_u64() != 0 && max_slot > message_slot {
            return Err(ValidationFailure::SlotAlreadyAdvanced {
                got: message_slot.as_u64(),
                want: max_slot.as_u64(),
            });
        }
    }

    let is_randao_msg = partial_signature_messages.kind == PartialSignatureKind::RandaoPartialSig;
    validate_beacon_duty(
        validation_context,
        message_slot,
        is_randao_msg,
        duty_provider.clone(),
    )?;

    // Check if we've seen messages for this slot already
    if let Some(signer_state) = operator_state.get_signer_state(&message_slot) {
        // Rule: peer must send only:
        // - 1 PostConsensusPartialSig, for Committee duty
        // - 1 RandaoPartialSig and 1 PostConsensusPartialSig for Proposer
        // - 1 SelectionProofPartialSig and 1 PostConsensusPartialSig for Aggregator
        // - 1 SelectionProofPartialSig and 1 PostConsensusPartialSig for Sync committee
        //   contribution
        // - 1 ValidatorRegistrationPartialSig for Validator Registration
        // - 1 VoluntaryExitPartialSig for Voluntary Exit
        signer_state.validate_partial_signature_limits(
            partial_signature_messages.kind,
            &validation_context.received_from,
        )?;
    }

    // Check timing constraints
    validate_slot_time(message_slot, validation_context)?;

    // Validate duty count
    validate_duty_count(
        validation_context,
        message_slot,
        operator_state,
        duty_provider.clone(),
    )?;

    // Process role-specific message count constraints
    // Safety: validator_count is bounded by SSV committee limits (max ~3000 validators per
    // committee), so multiplications like 2*V or 5*V cannot overflow usize.
    let validator_count = validation_context.committee_info.validator_indices.len();
    let message_count = partial_signature_messages.messages.len();

    match role {
        Role::Committee => {
            // Rule: Number of signatures must be <= min(2*V, V + SYNC_COMMITTEE_SIZE)
            let max_allowed = std::cmp::min(
                2 * validator_count,
                validator_count + validation_context.sync_committee_size,
            );

            if message_count > max_allowed {
                return Err(ValidationFailure::TooManyPartialSignatureMessages {
                    got: message_count,
                    limit: max_allowed,
                });
            }

            // Rule: A validator index can't appear more than 2 times
            let mut validator_index_count = HashMap::new();
            for message in &partial_signature_messages.messages {
                let count = validator_index_count
                    .entry(message.validator_index)
                    .or_insert(0);
                *count += 1;
                if *count > 2 {
                    return Err(ValidationFailure::TooManyValidatorIndexOccurrences {
                        validator_index: message.validator_index,
                        got: *count,
                        limit: 2,
                    });
                }
            }
        }
        Role::SyncCommittee => {
            if message_count > MAX_SIGNATURES_IN_SYNC_COMMITTEE {
                // Rule: Number of signatures must be <= MAX_SIGNATURES_IN_SYNC_COMMITTEE
                return Err(ValidationFailure::TooManyPartialSignatureMessages {
                    got: message_count,
                    limit: MAX_SIGNATURES_IN_SYNC_COMMITTEE,
                });
            }
        }
        Role::AggregatorCommittee => {
            // Formula: min(5*V, V + 4*sync_committee_size) where V = validator count.
            // Rationale: Each validator can produce 1 attestation + 4 sync messages = 5 max.
            // For large committees (V > sync_committee_size), the global sync committee size
            // caps it at V + 4*sync_committee_size. Examples: V=100 → 500, V=1000 → 3048.
            // Note: Kind validation already done by partial_signature_type_matches_role()
            let max_allowed = std::cmp::min(
                5 * validator_count,
                validator_count
                    + (SYNC_COMMITTEE_SUBNET_COUNT as usize
                        * validation_context.sync_committee_size),
            );
            if message_count > max_allowed {
                return Err(ValidationFailure::TooManyPartialSignatureMessages {
                    got: message_count,
                    limit: max_allowed,
                });
            }

            // Rule: A validator index can't appear more than 5 times
            // (1 attestation + 4 sync committee subnets = 5 max)
            let mut validator_index_count = HashMap::new();
            for message in &partial_signature_messages.messages {
                let count = validator_index_count
                    .entry(message.validator_index)
                    .or_insert(0);
                *count += 1;
                if *count > 5 {
                    return Err(ValidationFailure::TooManyValidatorIndexOccurrences {
                        validator_index: message.validator_index,
                        got: *count,
                        limit: 5,
                    });
                }
            }
        }
        // A RequestAuth packet carries one entry per configured builder entry, so its raw entry
        // count is bounded by the same constant that caps its distinct-root budget (SIP-94 §5
        // caps configured entries at 8). Repeated roots within the packet still count as raw
        // entries here; the budget in `update_for_partial_signature` counts distinct roots.
        // ProposerPreferences packets on this role keep the one-entry rule.
        Role::ProposerPreferences => {
            let limit = if is_request_auth_batch_role_kind(role, partial_signature_messages.kind) {
                MAX_REQUEST_AUTH_DISTINCT_ROOTS
            } else {
                1
            };
            if message_count > limit {
                return Err(ValidationFailure::TooManyPartialSignatureMessages {
                    got: message_count,
                    limit,
                });
            }
        }
        Role::Proposer => {
            let limit = if is_gloas_proposer_post(validation_context, partial_signature_messages) {
                2
            } else {
                1
            };
            if message_count > limit {
                return Err(ValidationFailure::TooManyPartialSignatureMessages {
                    got: message_count,
                    limit,
                });
            }
        }
        // Other per-validator duties keep singleton packets.
        Role::Aggregator
        | Role::ValidatorRegistration
        | Role::VoluntaryExit
        | Role::PTCAttester => {
            if message_count > 1 {
                return Err(ValidationFailure::TooManyPartialSignatureMessages {
                    got: message_count,
                    limit: 1,
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use bls::{Hash256, Signature};
    use duties_tracker::DutyAssignment;
    use fork::{Fork, ForkSchedule};
    use libp2p::PeerId;
    use openssl::{
        hash::MessageDigest,
        pkey::{PKey, Private, Public},
        rsa::Rsa,
        sign::Signer,
    };
    use slot_clock::{ManualSlotClock, SlotClock};
    use ssv_types::{
        OperatorId, RSA_SIGNATURE_SIZE, ValidatorIndex, VariableList,
        domain_type::DomainType,
        message::{MsgType, SSVMessage, SignedSSVMessage},
        partial_sig::PartialSignatureMessage,
    };
    use ssz::Encode;
    use types::{EthSpec, MainnetEthSpec, Slot};

    use super::*;
    use crate::{
        MessageAcceptance,
        tests::{
            FOUR_NODE_COMMITTEE, MockDutiesProvider, assert_validation_error,
            create_committee_info, create_message_id_for_test, create_operator_pub_keys,
            four_node_committee_and_keypair, generate_fork_schedule,
            generate_random_rsa_public_keys, generate_test_key_pair, spec_with_gloas, test_peer,
        },
    };

    // Options for creating test partial signature messages
    #[derive(Default)]
    pub struct PartialSigTestOptions {
        pub add_full_data: bool,
        pub different_message_signer: Option<OperatorId>,
        pub empty_messages: bool,
        pub validator_index: Option<ValidatorIndex>,
    }

    // Helper to create a partial signature message for testing
    pub fn create_test_partial_signature(
        role: Role,
        kind: PartialSignatureKind,
        signer: OperatorId,
        options: PartialSigTestOptions,
        operator_pk: Option<Rsa<Private>>,
    ) -> (PartialSignatureMessages, SignedSSVMessage) {
        let message_signer = options.different_message_signer.unwrap_or(signer);

        let messages = if options.empty_messages {
            vec![]
        } else {
            vec![PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: message_signer,
                validator_index: options.validator_index.unwrap_or(ValidatorIndex(0)),
            }]
        };

        let partial_sig_messages = PartialSignatureMessages {
            kind,
            slot: Slot::new(0),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(role);
        let ssv_msg_data = partial_sig_messages.as_ssz_bytes();
        let ssv_msg = SSVMessage::new(MsgType::SSVPartialSignatureMsgType, msg_id, ssv_msg_data)
            .expect("SSVMessage should be created");

        let full_data = if options.add_full_data {
            vec![0xCC; 32]
        } else {
            vec![]
        };

        let signature = if let Some(pk) = operator_pk {
            let p_key = PKey::from_rsa(pk.clone()).unwrap();
            let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
            signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
            vec![
                signer
                    .sign_to_vec()
                    .expect("Failed to sign message")
                    .try_into()
                    .expect("Signature should be 256 bytes"),
            ]
        } else {
            vec![[0xAA; RSA_SIGNATURE_SIZE]]
        };

        let signed_msg = SignedSSVMessage::new(signature, vec![signer], ssv_msg, full_data)
            .expect("SignedSSVMessage should be created");

        (partial_sig_messages, signed_msg)
    }

    // Import helper function from consensus_message tests or redefine here
    // Helper function to create a ValidationContext for testing
    fn create_test_validation_context<'a>(
        signed_msg: &'a SignedSSVMessage,
        committee_info: &'a crate::CommitteeInfo,
        role: Role,
        operator_pub_keys: &'a HashMap<OperatorId, Rsa<Public>>,
        fork_schedule: Arc<ForkSchedule>,
    ) -> ValidationContext<'a, ManualSlotClock> {
        create_test_validation_context_with_fork(
            signed_msg,
            committee_info,
            role,
            operator_pub_keys,
            Some(fork_schedule),
        )
    }

    // Helper function to create a ValidationContext with custom fork schedule
    fn create_test_validation_context_with_fork<'a>(
        signed_msg: &'a SignedSSVMessage,
        committee_info: &'a crate::CommitteeInfo,
        role: Role,
        operator_pub_keys: &'a HashMap<OperatorId, Rsa<Public>>,
        fork_schedule: Option<Arc<ForkSchedule>>,
    ) -> ValidationContext<'a, ManualSlotClock> {
        let fork_schedule = fork_schedule.unwrap_or_else(|| generate_fork_schedule(Fork::Alan));
        ValidationContext {
            signed_ssv_message: signed_msg,
            committee_info,
            role,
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
            operator_pub_keys,
            fork_schedule,
            spec: spec_with_gloas(None),
        }
    }

    fn signed_proposer_test_packet(
        role: Role,
        kind: PartialSignatureKind,
        private_key: &Rsa<Private>,
        entries: &[(u8, OperatorId, ValidatorIndex)],
    ) -> SignedSSVMessage {
        let messages = PartialSignatureMessages {
            kind,
            slot: Slot::new(0),
            messages: VariableList::new(
                entries
                    .iter()
                    .map(|(root, signer, index)| PartialSignatureMessage {
                        partial_signature: Signature::empty(),
                        signing_root: Hash256::repeat_byte(*root),
                        signer: *signer,
                        validator_index: *index,
                    })
                    .collect(),
            )
            .unwrap(),
        };
        let message = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            create_message_id_for_test(role),
            messages.as_ssz_bytes(),
        )
        .unwrap();
        let key = PKey::from_rsa(private_key.clone()).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &key).unwrap();
        signer.update(&message.as_ssz_bytes()).unwrap();
        SignedSSVMessage::new(
            vec![signer.sign_to_vec().unwrap().try_into().unwrap()],
            vec![OperatorId(1)],
            message,
            vec![],
        )
        .unwrap()
    }

    #[test]
    fn gloas_proposer_pair_is_order_independent_and_uses_one_packet_budget() {
        for roots in [[1, 2], [2, 1]] {
            // Arrange: one authenticated proposer packet with a block and envelope entry.
            let (committee, private_key, keys) = four_node_committee_and_keypair();
            let entries = roots.map(|root| (root, OperatorId(1), ValidatorIndex(0)));
            let message = signed_proposer_test_packet(
                Role::Proposer,
                PartialSignatureKind::PostConsensus,
                &private_key,
                &entries,
            );
            let mut state = DutyState::new(2 * SLOTS_PER_EPOCH_TEST as usize);
            let validate = |state: &mut DutyState| {
                let mut context = create_test_validation_context_with_fork(
                    &message,
                    &committee,
                    Role::Proposer,
                    &keys,
                    None,
                );
                context.spec = spec_with_gloas(Some(0));
                validate_partial_signature_message(
                    context,
                    state,
                    Arc::new(MockDutiesProvider::default()),
                )
            };

            // Act: admit the pair, then try to send another packet in the same round.
            let first = validate(&mut state);
            let repeated = validate(&mut state);

            // Assert: entry order is irrelevant, and two entries spend only one packet allowance.
            assert!(first.is_ok(), "pair order {roots:?}: {first:?}");
            assert!(matches!(
                repeated,
                Err(ValidationFailure::InvalidPartialSignatureTypeCount { .. })
            ));
        }
    }

    #[test]
    fn proposer_two_entry_allowance_is_gloas_post_consensus_only() {
        for (role, kind, gloas, count, accepted) in [
            (
                Role::Proposer,
                PartialSignatureKind::PostConsensus,
                true,
                1,
                true,
            ),
            (
                Role::Proposer,
                PartialSignatureKind::PostConsensus,
                true,
                2,
                true,
            ),
            (
                Role::Proposer,
                PartialSignatureKind::PostConsensus,
                true,
                3,
                false,
            ),
            (
                Role::Proposer,
                PartialSignatureKind::PostConsensus,
                false,
                1,
                true,
            ),
            (
                Role::Proposer,
                PartialSignatureKind::PostConsensus,
                false,
                2,
                false,
            ),
            (
                Role::Proposer,
                PartialSignatureKind::RandaoPartialSig,
                true,
                1,
                true,
            ),
            (
                Role::Proposer,
                PartialSignatureKind::RandaoPartialSig,
                true,
                2,
                false,
            ),
            (
                Role::Aggregator,
                PartialSignatureKind::PostConsensus,
                true,
                2,
                false,
            ),
        ] {
            // Arrange: hold membership and signing fixed while varying the fork/kind/count.
            let (committee, private_key, keys) = four_node_committee_and_keypair();
            let entries = (1..=count)
                .map(|root| (root, OperatorId(1), ValidatorIndex(0)))
                .collect::<Vec<_>>();
            let message = signed_proposer_test_packet(role, kind, &private_key, &entries);
            let mut context =
                create_test_validation_context_with_fork(&message, &committee, role, &keys, None);
            context.spec = spec_with_gloas(gloas.then_some(0));

            // Act: use the complete admission path, including RSA verification and duty checks.
            let result = validate_partial_signature_message(
                context,
                &mut DutyState::new(2 * SLOTS_PER_EPOCH_TEST as usize),
                Arc::new(MockDutiesProvider::default()),
            );

            // Assert: the allowance cannot leak into RANDAO, other duties or pre-Gloas slots.
            if accepted {
                assert!(
                    result.is_ok(),
                    "{role:?}/{kind:?}/{gloas}/{count}: {result:?}"
                );
            } else {
                assert!(
                    matches!(
                        result,
                        Err(ValidationFailure::TooManyPartialSignatureMessages { .. })
                    ),
                    "{result:?}"
                );
            }
        }
    }

    #[test]
    fn gloas_proposer_pair_rejects_inconsistent_signer_or_validator() {
        for different_signer in [false, true] {
            // Arrange: both entries belong to a real committee, but disagree internally.
            let (committee, private_key, keys) = four_node_committee_and_keypair();
            let second = if different_signer {
                (2, OperatorId(2), ValidatorIndex(0))
            } else {
                (2, OperatorId(1), ValidatorIndex(1))
            };
            let message = signed_proposer_test_packet(
                Role::Proposer,
                PartialSignatureKind::PostConsensus,
                &private_key,
                &[(1, OperatorId(1), ValidatorIndex(0)), second],
            );
            let mut context = create_test_validation_context_with_fork(
                &message,
                &committee,
                Role::Proposer,
                &keys,
                None,
            );
            context.spec = spec_with_gloas(Some(0));

            // Act: structural validation must precede locally known index membership.
            let result = validate_partial_signature_message(
                context,
                &mut DutyState::new(2 * SLOTS_PER_EPOCH_TEST as usize),
                Arc::new(MockDutiesProvider::default()),
            );

            // Assert: neither inconsistency can be admitted or hidden as a missing local duty.
            if different_signer {
                assert!(matches!(
                    result,
                    Err(ValidationFailure::InconsistentSigners)
                ));
            } else {
                assert!(
                    matches!(result, Err(ValidationFailure::InconsistentValidatorIndices)),
                    "{result:?}"
                );
            }
        }
    }

    #[test]
    fn test_aggregator_committee_message_count_small_committee() {
        // Small committee (V ≤ 512): min(5*V, V + 4*512) = 5*V
        // V=10: min(50, 2058) = 50
        let validator_count = 10;
        let max_allowed = 5 * validator_count; // 50

        // Should accept exactly the limit
        let result = validate_aggregator_committee_message_count(max_allowed, validator_count);
        assert!(result.is_ok());

        // Should reject one over the limit
        let result = validate_aggregator_committee_message_count(max_allowed + 1, validator_count);
        assert!(result.is_err());
    }

    #[test]
    fn test_aggregator_committee_message_count_large_committee() {
        // Large committee (V > 512): min(5*V, V + 4*512) = V + 2048
        // V=1000: min(5000, 3048) = 3048
        let validator_count = 1000;
        let max_allowed = validator_count + (4 * 512); // 3048

        // Should accept exactly the limit
        let result = validate_aggregator_committee_message_count(max_allowed, validator_count);
        assert!(result.is_ok());

        // Should reject one over the limit
        let result = validate_aggregator_committee_message_count(max_allowed + 1, validator_count);
        assert!(result.is_err());
    }

    #[test]
    fn test_aggregator_committee_message_count_boundary() {
        // Boundary case (V = 512): min(5*512, 512 + 4*512) = min(2560, 2560) = 2560
        let validator_count = 512;
        let max_allowed = 5 * validator_count; // 2560 (both formulas equal here)

        // Should accept exactly the limit
        let result = validate_aggregator_committee_message_count(max_allowed, validator_count);
        assert!(result.is_ok());

        // Should reject one over the limit
        let result = validate_aggregator_committee_message_count(max_allowed + 1, validator_count);
        assert!(result.is_err());
    }

    // Helper function for message count testing (kind validation done upstream)
    fn validate_aggregator_committee_message_count(
        message_count: usize,
        validator_count: usize,
    ) -> Result<(), ValidationFailure> {
        let sync_committee_size = MainnetEthSpec::sync_committee_size();
        let max_allowed = std::cmp::min(
            5 * validator_count,
            validator_count + (SYNC_COMMITTEE_SUBNET_COUNT as usize * sync_committee_size),
        );
        if message_count > max_allowed {
            return Err(ValidationFailure::TooManyPartialSignatureMessages {
                got: message_count,
                limit: max_allowed,
            });
        }
        Ok(())
    }

    #[test]
    fn test_partial_signature_message_with_invalid_type_for_role() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let (_, signed_msg) = create_test_partial_signature(
            Role::Committee,
            PartialSignatureKind::RandaoPartialSig, // Invalid for Committee role
            OperatorId(1),
            PartialSigTestOptions::default(),
            None,
        );

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Committee,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::PartialSignatureTypeRoleMismatch),
            "PartialSignatureTypeRoleMismatch",
        );
    }

    #[test]
    fn test_partial_signature_message_with_multiple_signers() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let (messages, _) = create_test_partial_signature(
            Role::Proposer,
            PartialSignatureKind::RandaoPartialSig,
            OperatorId(1),
            PartialSigTestOptions::default(),
            None,
        );

        // Create a new SignedSSVMessage with multiple signers
        let ssv_msg_data = messages.as_ssz_bytes();
        let msg_id = create_message_id_for_test(Role::Proposer);
        let ssv_msg = SSVMessage::new(MsgType::SSVPartialSignatureMsgType, msg_id, ssv_msg_data)
            .expect("SSVMessage should be created");

        // Multiple signers - this should fail
        let signers = vec![OperatorId(1), OperatorId(2)];
        let signatures = vec![[0xAA; RSA_SIGNATURE_SIZE], [0xBB; RSA_SIGNATURE_SIZE]];

        let signed_msg = SignedSSVMessage::new(signatures, signers, ssv_msg, vec![])
            .expect("SignedSSVMessage should be created");

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::PartialSigOneSigner),
            "PartialSigOneSigner",
        );
    }

    #[test]
    fn test_partial_signature_message_with_full_data() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let (_, signed_msg) = create_test_partial_signature(
            Role::Proposer,
            PartialSignatureKind::RandaoPartialSig,
            OperatorId(1),
            PartialSigTestOptions {
                add_full_data: true,
                ..Default::default()
            },
            None,
        );

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::FullDataNotInConsensusMessage),
            "FullDataNotInConsensusMessage",
        );
    }

    #[test]
    fn test_partial_signature_message_inconsistent_signers() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let (_, signed_msg) = create_test_partial_signature(
            Role::Proposer,
            PartialSignatureKind::RandaoPartialSig,
            OperatorId(1),
            PartialSigTestOptions {
                different_message_signer: Some(OperatorId(42)),
                ..Default::default()
            },
            None,
        );

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::InconsistentSigners),
            "InconsistentSigners",
        );
    }

    #[test]
    fn test_partial_signature_message_no_messages() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let (_, signed_msg) = create_test_partial_signature(
            Role::Proposer,
            PartialSignatureKind::RandaoPartialSig,
            OperatorId(1),
            PartialSigTestOptions {
                empty_messages: true,
                ..Default::default()
            },
            None,
        );

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::NoPartialSignatureMessages),
            "NoPartialSignatureMessages",
        );
    }

    #[test]
    fn test_partial_signature_message_successful() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();

        let (_, signed_msg) = create_test_partial_signature(
            Role::Proposer,
            PartialSignatureKind::RandaoPartialSig,
            OperatorId(1),
            PartialSigTestOptions::default(),
            Some(private_key),
        );

        let binding = [public_key];
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), binding.to_vec());

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert!(
            result.is_ok(),
            "{}",
            format!("Expected successful validation but got: {result:?}")
        );

        if let Ok(ValidatedSSVMessage::PartialSignatureMessages(messages)) = result {
            assert_eq!(messages.kind, PartialSignatureKind::RandaoPartialSig);
            assert_eq!(messages.messages.len(), 1);
            assert_eq!(messages.messages[0].signer, OperatorId(1));
        } else {
            panic!("Expected PartialSignatureMessages in successful validation");
        }
    }

    #[test]
    fn test_validator_index_mismatch() {
        // Create committee info with specific validator indices
        let mut committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        committee_info.validator_indices = vec![ValidatorIndex(10), ValidatorIndex(20)];

        let (_, signed_msg) = create_test_partial_signature(
            Role::Proposer,
            PartialSignatureKind::RandaoPartialSig,
            OperatorId(1),
            PartialSigTestOptions {
                validator_index: Some(ValidatorIndex(30)), // Not in committee
                ..Default::default()
            },
            None,
        );

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer, // Not a committee role, so validator index is checked
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::ValidatorIndexMismatch),
            "ValidatorIndexMismatch",
        );
    }

    /// Runs a single-validator partial signature message through validation with an empty
    /// `validator_indices` (validator known locally, beacon index not synced yet).
    fn validate_with_empty_validator_indices(
        role: Role,
        kind: PartialSignatureKind,
    ) -> Result<ValidatedSSVMessage, ValidationFailure> {
        let mut committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        committee_info.validator_indices = vec![];

        let (_, signed_msg) = create_test_partial_signature(
            role,
            kind,
            OperatorId(1),
            PartialSigTestOptions::default(),
            None,
        );

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            role,
            &map,
            generate_fork_schedule(Fork::Alan),
        );

        validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        )
    }

    fn assert_no_share_metadata_ignored(result: Result<ValidatedSSVMessage, ValidationFailure>) {
        assert_validation_error(
            result,
            |failure| {
                matches!(failure, ValidationFailure::NoShareMetadata)
                    && MessageAcceptance::from(failure) == MessageAcceptance::Ignore
            },
            "NoShareMetadata (Ignore)",
        );
    }

    #[test]
    fn test_proposer_missing_validator_index_returns_no_share_metadata() {
        // PostConsensus, not RANDAO, so the first-slot RANDAO carve-out does not apply
        let result = validate_with_empty_validator_indices(
            Role::Proposer,
            PartialSignatureKind::PostConsensus,
        );

        assert_no_share_metadata_ignored(result);
    }

    #[test]
    fn test_sync_committee_missing_validator_index_returns_no_share_metadata() {
        let result = validate_with_empty_validator_indices(
            Role::SyncCommittee,
            PartialSignatureKind::PostConsensus,
        );

        assert_no_share_metadata_ignored(result);
    }

    #[test]
    fn test_committee_role_missing_validator_index_skips_single_index_lookup() {
        // Committee roles never look up a single validator index, so validation proceeds past
        // validate_beacon_duty. With zero known validators the per-slot duty limit is 0, which
        // is the downstream failure we expect to reach instead of NoShareMetadata.
        let result = validate_with_empty_validator_indices(
            Role::Committee,
            PartialSignatureKind::PostConsensus,
        );

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::ExcessiveDutyCount {
                        limit: 0,
                        role: Role::Committee,
                        ..
                    }
                ) && MessageAcceptance::from(failure) == MessageAcceptance::Ignore
            },
            "ExcessiveDutyCount (Ignore)",
        );
    }

    #[test]
    fn test_committee_role_skips_validator_index_check() {
        // Create committee info with specific validator indices
        let mut committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        committee_info.validator_indices = vec![ValidatorIndex(10), ValidatorIndex(20)];

        let (private_key, public_key) = generate_test_key_pair();

        let (_, signed_msg) = create_test_partial_signature(
            Role::Committee,
            PartialSignatureKind::PostConsensus, // Valid for Committee role
            OperatorId(1),
            PartialSigTestOptions {
                validator_index: Some(ValidatorIndex(30)), /* Not in committee, but ignored for
                                                            * Committee role */
                ..Default::default()
            },
            Some(private_key),
        );

        let binding = [public_key];
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), binding.to_vec());

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Committee, // Committee role, so validator index is not checked
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert!(
            result.is_ok(),
            "{}",
            format!("Expected successful validation for Committee role, but got: {result:?}")
        );
    }

    #[test]
    fn test_aggregator_committee_role_skips_validator_index_check() {
        // Create committee info with specific validator indices
        let mut committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        committee_info.validator_indices = vec![ValidatorIndex(10), ValidatorIndex(20)];

        let (private_key, public_key) = generate_test_key_pair();

        let (_, signed_msg) = create_test_partial_signature(
            Role::AggregatorCommittee,
            PartialSignatureKind::AggregatorCommitteePartialSig,
            OperatorId(1),
            PartialSigTestOptions {
                validator_index: Some(ValidatorIndex(30)), /* Not in committee, but ignored for
                                                            * AggregatorCommittee role */
                ..Default::default()
            },
            Some(private_key),
        );

        let binding = [public_key];
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), binding.to_vec());

        // Create fork schedule with Boole at epoch 0 (active from start)
        let fork_schedule = generate_fork_schedule(Fork::Boole);

        let validation_context = create_test_validation_context_with_fork(
            &signed_msg,
            &committee_info,
            Role::AggregatorCommittee, /* AggregatorCommittee role, so validator index is not
                                        * checked */
            &map,
            Some(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert!(
            result.is_ok(),
            "{}",
            format!(
                "Expected successful validation for AggregatorCommittee role with unknown validator index, but got: {result:?}"
            )
        );
    }

    fn create_partial_signature_messages_with_count(count: usize) -> Vec<PartialSignatureMessage> {
        let mut messages = vec![];
        for _ in 0..count {
            messages.push(PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: OperatorId(1),
                validator_index: ValidatorIndex(0),
            });
        }
        messages
    }

    /// Helper function to validate sync committee partial signatures with a given message count.
    /// Returns the validation result for assertion in individual tests.
    fn validate_sync_committee_signature_count(
        message_count: usize,
        kind: PartialSignatureKind,
    ) -> Result<ValidatedSSVMessage, ValidationFailure> {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        let messages = create_partial_signature_messages_with_count(message_count);

        let partial_sig_messages = PartialSignatureMessages {
            kind,
            slot: Slot::new(0),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::SyncCommittee);
        let ssv_msg_data = partial_sig_messages.as_ssz_bytes();
        let ssv_msg = SSVMessage::new(MsgType::SSVPartialSignatureMsgType, msg_id, ssv_msg_data)
            .expect("SSVMessage should be created");

        let (private_key, public_key) = generate_test_key_pair();
        let p_key = PKey::from_rsa(private_key).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = vec![
            signer
                .sign_to_vec()
                .expect("Failed to sign message")
                .try_into()
                .expect("Signature should be 256 bytes"),
        ];

        let signed_msg = SignedSSVMessage::new(signature, vec![OperatorId(1)], ssv_msg, vec![])
            .expect("SignedSSVMessage should be created");

        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::SyncCommittee,
            &map,
            Arc::new(fork_schedule),
        );

        validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        )
    }

    #[test]
    fn test_too_many_partial_signature_messages() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        // Create messages with more than allowed count
        let messages = create_partial_signature_messages_with_count(3);

        let partial_sig_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::PostConsensus,
            slot: Slot::new(0),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::Proposer); // Not committee role
        let ssv_msg_data = partial_sig_messages.as_ssz_bytes();
        let ssv_msg = SSVMessage::new(MsgType::SSVPartialSignatureMsgType, msg_id, ssv_msg_data)
            .expect("SSVMessage should be created");

        let signed_msg = SignedSSVMessage::new(
            vec![[0xAA; RSA_SIGNATURE_SIZE]],
            vec![OperatorId(1)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyPartialSignatureMessages { .. }
                )
            },
            "TooManyPartialSignatureMessages",
        );
    }

    #[test]
    fn test_sync_committee_accepts_multiple_signatures_within_limit() {
        // Test 3 signatures (well within the limit)
        let result =
            validate_sync_committee_signature_count(3, PartialSignatureKind::PostConsensus);

        assert!(
            result.is_ok(),
            "{}",
            format!("Expected successful validation but got: {result:?}")
        );
    }

    #[test]
    fn contribution_proofs_accept_thirteen_repeated_validator_entries() {
        let result =
            validate_sync_committee_signature_count(13, PartialSignatureKind::ContributionProofs);

        assert!(
            result.is_ok(),
            "{}",
            format!("Expected successful validation for 13 signatures but got: {result:?}")
        );
    }

    #[test]
    fn contribution_proofs_reject_fourteen_repeated_validator_entries() {
        let result =
            validate_sync_committee_signature_count(14, PartialSignatureKind::ContributionProofs);

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyPartialSignatureMessages { got: 14, limit: 13 }
                )
            },
            "TooManyPartialSignatureMessages with got=14, limit=13",
        );
    }

    #[test]
    fn test_sync_committee_accepts_single_signature() {
        // Test 1 signature (minimal case)
        let result =
            validate_sync_committee_signature_count(1, PartialSignatureKind::PostConsensus);

        assert!(
            result.is_ok(),
            "{}",
            format!("Expected successful validation for single signature but got: {result:?}")
        );
    }

    #[test]
    fn test_committee_validator_index_exceeds_limit() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);

        // Create messages with a validator index that appears 3 times (exceeds limit of 2)
        let messages = create_partial_signature_messages_with_count(3);

        let partial_sig_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::PostConsensus,
            slot: Slot::new(0),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::Committee);
        let ssv_msg_data = partial_sig_messages.as_ssz_bytes();
        let ssv_msg = SSVMessage::new(MsgType::SSVPartialSignatureMsgType, msg_id, ssv_msg_data)
            .expect("SSVMessage should be created");

        let signed_msg = SignedSSVMessage::new(
            vec![[0xAA; RSA_SIGNATURE_SIZE]],
            vec![OperatorId(1)],
            ssv_msg,
            vec![],
        )
        .expect("SignedSSVMessage should be created");

        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Committee,
            &map,
            Arc::new(fork_schedule),
        );

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyValidatorIndexOccurrences { limit: 2, .. }
                )
            },
            "TooManyValidatorIndexOccurrences",
        );
    }

    // TTL test constants
    const SLOTS_PER_EPOCH_TEST: u64 = 32;
    const LATE_SLOT_ALLOWANCE_TEST: u64 = 2;
    const TTL_SLOTS: u64 = SLOTS_PER_EPOCH_TEST + LATE_SLOT_ALLOWANCE_TEST; // 34 slots
    const BEYOND_TTL_SLOTS: u64 = 40;
    // Past the short slot-bound TTL (1 + LATE_SLOT_ALLOWANCE_TEST = 3 slots),
    // well within the committee TTL (TTL_SLOTS = 34). Lets a test prove which
    // TTL bucket a role is in, rather than just probing a boundary.
    const COMMITTEE_TTL_BUCKET_SLOTS: u64 = 20;

    // Helper to create validation context for TTL tests
    fn create_ttl_validation_context<'a>(
        signed_msg: &'a SignedSSVMessage,
        committee_info: &'a crate::CommitteeInfo,
        role: Role,
        operator_pub_keys: &'a HashMap<OperatorId, Rsa<Public>>,
        slots_late: u64,
        fork_schedule: Arc<ForkSchedule>,
    ) -> ValidationContext<'a, ManualSlotClock> {
        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(12),
        );
        slot_clock.advance_slot();

        ValidationContext {
            signed_ssv_message: signed_msg,
            committee_info,
            role,
            received_from: test_peer(),
            received_at: now + Duration::from_secs(12 * slots_late),
            slots_per_epoch: SLOTS_PER_EPOCH_TEST,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys,
            fork_schedule,
            spec: spec_with_gloas(None),
        }
    }

    // Helper to create a signed partial signature message for TTL tests
    fn create_signed_partial_sig_message(
        role: Role,
        kind: PartialSignatureKind,
        signer_id: OperatorId,
        private_key: &Rsa<Private>,
    ) -> SignedSSVMessage {
        create_signed_partial_sig_message_at(role, kind, signer_id, private_key, Slot::new(1))
    }

    fn create_signed_partial_sig_message_at(
        role: Role,
        kind: PartialSignatureKind,
        signer_id: OperatorId,
        private_key: &Rsa<Private>,
        slot: Slot,
    ) -> SignedSSVMessage {
        let (mut partial_sig_messages, _) = create_test_partial_signature(
            role,
            kind,
            signer_id,
            PartialSigTestOptions::default(),
            Some(private_key.clone()),
        );
        partial_sig_messages.slot = slot;

        let msg_id = create_message_id_for_test(role);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key.clone()).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        SignedSSVMessage::new(vec![signature], vec![signer_id], ssv_msg, vec![]).unwrap()
    }

    #[test]
    fn test_validator_registration_within_ttl_accepted() {
        // Setup
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ValidatorRegistration,
            PartialSignatureKind::ValidatorRegistration,
            OperatorId(1),
            &private_key,
        );

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_ttl_validation_context(
            &signed_msg,
            &committee_info,
            Role::ValidatorRegistration,
            &map,
            TTL_SLOTS,
            Arc::new(fork_schedule),
        );

        // Execute
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Assert
        assert!(result.is_ok(), "Expected ok but got: {result:?}");
    }

    #[test]
    fn test_validator_registration_beyond_ttl_rejected() {
        // Setup
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ValidatorRegistration,
            PartialSignatureKind::ValidatorRegistration,
            OperatorId(1),
            &private_key,
        );

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_ttl_validation_context(
            &signed_msg,
            &committee_info,
            Role::ValidatorRegistration,
            &map,
            BEYOND_TTL_SLOTS,
            Arc::new(fork_schedule),
        );

        // Execute
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::LateSlotMessage { .. }),
            "LateSlotMessage",
        );
    }

    #[test]
    fn test_validator_registration_rejected_after_gloas() {
        // Setup
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ValidatorRegistration,
            PartialSignatureKind::ValidatorRegistration,
            OperatorId(1),
            &private_key,
        );

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let mut validation_context = create_ttl_validation_context(
            &signed_msg,
            &committee_info,
            Role::ValidatorRegistration,
            &map,
            TTL_SLOTS,
            Arc::new(fork_schedule),
        );
        // ValidatorRegistration is deprecated at Gloas; the role gate reads the Ethereum
        // fork from the spec. The message slot (1) is in epoch 0, where Gloas is active.
        validation_context.spec = spec_with_gloas(Some(0));

        // Execute
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Assert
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
            "RoleNotActiveAfterEthFork (ValidatorRegistration post-Gloas)",
        );
    }

    #[test]
    fn test_voluntary_exit_within_ttl_accepted() {
        // Setup
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::VoluntaryExit,
            PartialSignatureKind::VoluntaryExit,
            OperatorId(1),
            &private_key,
        );

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_ttl_validation_context(
            &signed_msg,
            &committee_info,
            Role::VoluntaryExit,
            &map,
            TTL_SLOTS,
            Arc::new(fork_schedule),
        );

        // Execute
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 1,
                ..Default::default()
            }),
        );

        // Assert
        assert!(result.is_ok(), "Expected ok but got: {result:?}");
    }

    #[test]
    fn test_aggregator_committee_skips_slot_advancement_check() {
        // Test that AggregatorCommittee role skips the slot advancement check
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let signer_id = OperatorId(1);

        // Create partial signature for slot 1
        let (mut partial_sig_messages, _) = create_test_partial_signature(
            Role::AggregatorCommittee,
            PartialSignatureKind::AggregatorCommitteePartialSig,
            signer_id,
            PartialSigTestOptions::default(),
            Some(private_key.clone()),
        );
        partial_sig_messages.slot = Slot::new(1);

        let msg_id = create_message_id_for_test(Role::AggregatorCommittee);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        let signed_msg =
            SignedSSVMessage::new(vec![signature], vec![signer_id], ssv_msg, vec![]).unwrap();

        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        // Create a validation context where slot 1 has started
        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(1),                            // Current slot is 1
            now.duration_since(UNIX_EPOCH).unwrap(), // Slot 1 starts now
            Duration::from_secs(12),
        );

        // Create fork schedule with Boole at epoch 0 (active from start)
        let fork_schedule = generate_fork_schedule(Fork::Boole);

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
            spec: spec_with_gloas(None),
        };

        // Create a duty state where the operator has already advanced to slot 10
        let mut duty_state = DutyState::new(64);
        // Process a dummy message for slot 10 to advance the operator's max_slot
        let dummy_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::AggregatorCommitteePartialSig,
            slot: Slot::new(10),
            messages: VariableList::new(vec![PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: signer_id,
                validator_index: ValidatorIndex(0),
            }])
            .unwrap(),
        };
        duty_state
            .update_for_partial_signature(&dummy_messages, &signer_id, Some(test_peer()))
            .unwrap();

        // Now validate a message for slot 1 (which is "old")
        let result = validate_partial_signature_message(
            validation_context,
            &mut duty_state,
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Should succeed because AggregatorCommittee skips the slot advancement check
        assert!(
            result.is_ok(),
            "Expected AggregatorCommittee to skip slot advancement check, but got: {:?}",
            result
        );
    }

    #[test]
    fn test_aggregator_committee_validator_index_occurrence_limit() {
        // Test that AggregatorCommittee allows up to 5 occurrences of the same validator index
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();

        // Create messages with the same validator index repeated 5 times (should pass)
        let messages: Vec<_> = (0..5)
            .map(|_| PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: OperatorId(1),
                validator_index: ValidatorIndex(100), // Same validator index
            })
            .collect();

        let partial_sig_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::AggregatorCommitteePartialSig,
            slot: Slot::new(1),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::AggregatorCommittee);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key.clone()).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        let signed_msg =
            SignedSSVMessage::new(vec![signature], vec![OperatorId(1)], ssv_msg, vec![]).unwrap();

        let map = create_operator_pub_keys(
            committee_info.committee_members.clone(),
            vec![public_key.clone()],
        );

        // Create a validation context where slot 1 has started
        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(1),                            // Current slot is 1
            now.duration_since(UNIX_EPOCH).unwrap(), // Slot 1 starts now
            Duration::from_secs(12),
        );

        // Create fork schedule with Boole at epoch 0 (active from start)
        let fork_schedule = generate_fork_schedule(Fork::Boole);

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
            fork_schedule: fork_schedule.clone(),
            spec: spec_with_gloas(None),
        };

        // Should succeed with 5 occurrences
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert!(
            result.is_ok(),
            "Expected 5 occurrences of same validator index to be valid for AggregatorCommittee, but got: {:?}",
            result
        );

        // Now test with 6 occurrences (should fail)
        let messages: Vec<_> = (0..6)
            .map(|_| PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: OperatorId(1),
                validator_index: ValidatorIndex(100), // Same validator index
            })
            .collect();

        let partial_sig_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::AggregatorCommitteePartialSig,
            slot: Slot::new(1),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::AggregatorCommittee);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        let signed_msg =
            SignedSSVMessage::new(vec![signature], vec![OperatorId(1)], ssv_msg, vec![]).unwrap();

        // Reuse the same slot clock and fork schedule from the first part
        let slot_clock2 = ManualSlotClock::new(
            Slot::new(1),                            // Current slot is 1
            now.duration_since(UNIX_EPOCH).unwrap(), // Slot 1 starts now
            Duration::from_secs(12),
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
            slot_clock: slot_clock2,
            operator_pub_keys: &map,
            fork_schedule,
            spec: spec_with_gloas(None),
        };

        // Should fail with 6 occurrences
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(2),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyValidatorIndexOccurrences { limit: 5, .. }
                )
            },
            "TooManyValidatorIndexOccurrences (limit exceeded for AggregatorCommittee)",
        );
    }

    #[test]
    fn test_ptc_attester_rejects_multiple_messages_per_packet() {
        // PTC is validator-scoped: exactly one PayloadAttestationMessage per
        // packet. The per-validator `> 1` bound rejects a second message, which
        // also subsumes the validator-index occurrence cap (two messages for the
        // same index would already trip `> 1`).
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        // ValidatorIndex(123) is in the test committee's validator_indices, so
        // each message passes the per-validator index check; the second message
        // then trips the `> 1` packet bound.
        let messages: Vec<_> = (0..2)
            .map(|_| PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: OperatorId(1),
                validator_index: ValidatorIndex(123),
            })
            .collect();

        let partial_sig_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::PTCAttester,
            slot: Slot::new(1),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::PTCAttester);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        let signed_msg =
            SignedSSVMessage::new(vec![signature], vec![OperatorId(1)], ssv_msg, vec![]).unwrap();

        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(1),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(12),
        );

        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::PTCAttester,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: 32,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(Fork::Boole),
            spec: spec_with_gloas(Some(0)),
        };

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyPartialSignatureMessages { limit: 1, .. }
                )
            },
            "TooManyPartialSignatureMessages (PTC cap 1 per packet)",
        );
    }

    #[test]
    fn test_ptc_attester_rejected_before_gloas() {
        use crate::validate_role_for_fork;

        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::PTCAttester,
            PartialSignatureKind::PTCAttester,
            OperatorId(1),
            &private_key,
        );

        let fork_schedule = generate_fork_schedule(Fork::Boole);
        let validation_context = create_test_validation_context_with_fork(
            &signed_msg,
            &committee_info,
            Role::PTCAttester,
            &map,
            Some(fork_schedule),
        );

        let result = validate_role_for_fork(Slot::new(0), &validation_context);
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::RoleNotActiveBeforeEthFork {
                        minimum_fork: types::ForkName::Gloas,
                        ..
                    }
                )
            },
            "RoleNotActiveBeforeEthFork (PTCAttester pre-Gloas)",
        );
    }

    #[test]
    fn test_validator_registration_rejected_at_gloas_boundary() {
        use crate::validate_role_for_fork;

        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ValidatorRegistration,
            PartialSignatureKind::ValidatorRegistration,
            OperatorId(1),
            &private_key,
        );

        let fork_schedule = generate_fork_schedule(Fork::Boole);
        let mut validation_context = create_test_validation_context_with_fork(
            &signed_msg,
            &committee_info,
            Role::ValidatorRegistration,
            &map,
            Some(fork_schedule),
        );
        // The role gate reads the Ethereum fork from the spec; Gloas activates at epoch 2.
        validation_context.spec = spec_with_gloas(Some(2));

        // Slot 63 is the last slot of epoch 1 (32 slots per epoch): still pre-Gloas,
        // so registrations remain valid.
        let result = validate_role_for_fork(Slot::new(63), &validation_context);
        assert!(result.is_ok(), "Expected ok but got: {result:?}");

        // Slot 64 is the first slot of epoch 2: Gloas is active, the deprecated
        // duty is rejected.
        let result = validate_role_for_fork(Slot::new(64), &validation_context);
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
            "RoleNotActiveAfterEthFork (ValidatorRegistration post-Gloas)",
        );

        // Pins the mainnet no-op: with Gloas unscheduled, the deprecation gate
        // never fires regardless of slot.
        validation_context.spec = spec_with_gloas(None);
        let result = validate_role_for_fork(Slot::new(100_000), &validation_context);
        assert!(result.is_ok(), "Expected ok but got: {result:?}");
    }

    /// SIP-94 §7: registration retirement uses the local epoch, while slot validity and
    /// partial-signature semantics retain their existing rejection precedence.
    fn validate_registration_at_epoch(
        message_slot: u64,
        received_slot: u64,
        current_slot: Option<u64>,
        gloas_epoch: Option<u64>,
        kind: PartialSignatureKind,
    ) -> Result<ValidatedSSVMessage, ValidationFailure> {
        let (committee_info, private_key, map) = four_node_committee_and_keypair();
        let signed = create_signed_partial_sig_message_at(
            Role::ValidatorRegistration,
            kind,
            OperatorId(1),
            &private_key,
            Slot::new(message_slot),
        );
        let genesis = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let received_at = proposer_preferences_slot_start(genesis, received_slot);
        let mut context = create_proposer_preferences_context_at(
            &signed,
            &committee_info,
            &map,
            genesis,
            received_at,
        );
        context.role = Role::ValidatorRegistration;
        context.spec = spec_with_gloas(gloas_epoch);
        context.fork_schedule = generate_fork_schedule(Fork::Alan);
        if let Some(slot) = current_slot {
            context.slot_clock.set_slot(slot);
        } else {
            context.slot_clock.set_current_time(Duration::ZERO);
            assert!(context.slot_clock.now().is_none());
        }
        validate_partial_signature_message(
            context,
            &mut DutyState::new(128),
            Arc::new(MockDutiesProvider::default()),
        )
    }

    #[test]
    fn test_validator_registration_pre_fork_slot_accepted_during_gloas_epoch() {
        // Arrange: the last pre-fork slot is still within the registration TTL.
        for received_slot in [64, 95] {
            // Act: receive at the first and last slots of the Gloas epoch.
            let result = validate_registration_at_epoch(
                63,
                received_slot,
                Some(received_slot),
                Some(2),
                PartialSignatureKind::ValidatorRegistration,
            );
            // Assert: the slot-based gate permits these pre-fork registrations.
            assert!(result.is_ok(), "receipt slot {received_slot}: {result:?}");
        }
    }

    #[test]
    fn test_validator_registration_pre_fork_slot_ignored_after_gloas_epoch() {
        // Arrange: slot 63 remains within its TTL at receipt slot 96.
        // Act: local time has reached the first epoch after Gloas.
        let result = validate_registration_at_epoch(
            63,
            96,
            Some(96),
            Some(2),
            PartialSignatureKind::ValidatorRegistration,
        );
        // Assert: retirement is an Ignore verdict even for an otherwise valid packet.
        let failure = result.expect_err("registration is retired after the Gloas epoch");
        assert!(matches!(
            failure,
            ValidationFailure::ValidatorRegistrationRetired
        ));
        assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Ignore);
    }

    #[test]
    fn test_validator_registration_retirement_uses_slot_clock_epoch() {
        // Arrange: receipt timestamp is still in epoch 2, but local time is epoch 3.
        // Act: the local slot clock alone determines retirement.
        let result = validate_registration_at_epoch(
            63,
            95,
            Some(96),
            Some(2),
            PartialSignatureKind::ValidatorRegistration,
        );
        // Assert: an older receipt timestamp cannot keep registration active.
        let failure = result.expect_err("local epoch should retire registration");
        assert!(matches!(
            failure,
            ValidationFailure::ValidatorRegistrationRetired
        ));
        assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Ignore);
    }

    #[test]
    fn test_validator_registration_retirement_unscheduled_fork_noop() {
        // Arrange and act: no Gloas epoch is scheduled, with the same receipt as retirement.
        let result = validate_registration_at_epoch(
            63,
            96,
            Some(96),
            None,
            PartialSignatureKind::ValidatorRegistration,
        );
        // Assert: registration retains its existing TTL behavior.
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn test_validator_registration_retirement_unavailable_clock_noop() {
        // Arrange and act: the clock cannot determine the current slot.
        let result = validate_registration_at_epoch(
            63,
            96,
            None,
            Some(2),
            PartialSignatureKind::ValidatorRegistration,
        );
        // Assert: an unavailable local clock does not retire registration.
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn test_validator_registration_gloas_slot_reject_precedes_retirement() {
        // Arrange and act: both the message slot and local epoch are after Gloas.
        let result = validate_registration_at_epoch(
            64,
            96,
            Some(96),
            Some(2),
            PartialSignatureKind::ValidatorRegistration,
        );
        // Assert: the existing slot-based rejection wins over the new Ignore gate.
        let failure = result.expect_err("Gloas-slot registration must be rejected");
        assert!(matches!(
            failure,
            ValidationFailure::RoleNotActiveAfterEthFork {
                role: Role::ValidatorRegistration,
                ..
            }
        ));
        assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Reject);
    }

    #[test]
    fn test_validator_registration_kind_mismatch_reject_precedes_retirement() {
        // Arrange and act: registration role carries an unrelated kind after retirement.
        let result = validate_registration_at_epoch(
            63,
            96,
            Some(96),
            Some(2),
            PartialSignatureKind::VoluntaryExit,
        );
        // Assert: retirement must not change the classification of this malformed packet.
        let failure = result.expect_err("kind mismatch must be rejected");
        assert!(matches!(
            failure,
            ValidationFailure::PartialSignatureTypeRoleMismatch
        ));
        assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Reject);
    }

    #[test]
    fn test_ptc_attester_within_ttl_accepted() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::PTCAttester,
            PartialSignatureKind::PTCAttester,
            OperatorId(1),
            &private_key,
        );

        // PTC output is only useful for its own slot (the aggregated payload
        // attestation is gossip-valid for that slot and includable only at
        // slot + 1), so PTCAttester uses the short TTL
        // (1 + LATE_SLOT_ALLOWANCE = 3 slots). Two slots late is inside it.
        let mut validation_context = create_ttl_validation_context(
            &signed_msg,
            &committee_info,
            Role::PTCAttester,
            &map,
            LATE_SLOT_ALLOWANCE_TEST,
            generate_fork_schedule(Fork::Boole),
        );
        // PTCAttester only exists post-Gloas; the role gate reads the Ethereum fork from the spec.
        validation_context.spec = spec_with_gloas(Some(0));

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert!(result.is_ok(), "Expected ok but got: {result:?}");
    }

    #[test]
    fn test_ptc_attester_beyond_short_ttl_rejected() {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::PTCAttester,
            PartialSignatureKind::PTCAttester,
            OperatorId(1),
            &private_key,
        );

        // 20 slots late would still be inside the long (committee) TTL of 34
        // slots; rejecting it pins PTCAttester to the short slot-bound bucket.
        let mut validation_context = create_ttl_validation_context(
            &signed_msg,
            &committee_info,
            Role::PTCAttester,
            &map,
            COMMITTEE_TTL_BUCKET_SLOTS,
            generate_fork_schedule(Fork::Boole),
        );
        // PTCAttester only exists post-Gloas; the role gate reads the Ethereum fork from the spec.
        validation_context.spec = spec_with_gloas(Some(0));

        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::LateSlotMessage { .. }),
            "LateSlotMessage (PTCAttester past short TTL)",
        );
    }

    #[test]
    fn test_ptc_attester_binds_ptc_attester_kind() {
        // PTC binds to its own PartialSignatureKind::PTCAttester (no longer
        // PostConsensus). Mapping to ValidationFailure::PartialSignatureTypeRoleMismatch
        // is covered end-to-end by test_partial_signature_message_with_invalid_type_for_role.
        assert!(partial_signature_type_matches_role(
            PartialSignatureKind::PTCAttester,
            Role::PTCAttester,
        ));
        assert!(!partial_signature_type_matches_role(
            PartialSignatureKind::PostConsensus,
            Role::PTCAttester,
        ));
    }

    // ==================== ProposerPreferences tests ====================
    //
    // ProposerPreferences (wire byte [8,0,0,0]) is validator-scoped and non-QBFT.
    // It mirrors PTCAttester's fork gate (post-Gloas only) and per-packet cap (1),
    // but its envelope slot is the duty's (possibly future) `proposal_slot`, not the
    // current send slot. That single semantic change drives six role-scoped rules:
    //   1. earliness: SIP-94 §7 permits arrival from the start of the proposal epoch minus
    //      `min_seed_lookahead`, with clock tolerance; every other role keeps its slot boundary;
    //   2. lateness: a TIGHT TTL of `LATE_SLOT_ALLOWANCE` slots past `proposal_slot`;
    //   3. no monotonic slot-advance (a lower `proposal_slot` is a concurrent duty, not a stale
    //      one);
    //   4. proposer-assignment arm keyed on `proposal_slot` in `validate_beacon_duty`;
    //   5. a per-role `DutyState` ring sized to cover the lookahead so a future-slot write cannot
    //      evict a live slot's dedup state;
    //   6. per-`proposal_slot` signing-root dedup capped at
    //      `MAX_PROPOSER_PREFERENCES_DISTINCT_ROOTS` (over-cap → `TooManyDistinctSigningRoots` /
    //      Ignore, any repeat of a recorded root → `RelayedDuplicateMessage` / Ignore, regardless
    //      of the propagation peer; SIP-94 §7).

    /// Epoch at which the Ethereum Gloas fork activates in the ProposerPreferences
    /// fork-gate tests. Message slots below `GLOAS_ACTIVATION_EPOCH * SLOTS_PER_EPOCH_TEST`
    /// are pre-Gloas and must be rejected.
    const GLOAS_ACTIVATION_EPOCH: u64 = 1;

    /// Builds a signed ProposerPreferences partial-signature packet with a caller-chosen
    /// `signing_root` and envelope `proposal_slot`. The envelope slot IS the duty's
    /// `proposal_slot` (a possibly-future slot), and it alone governs earliness, lateness,
    /// the proposer-assignment check, and per-`proposal_slot` signing-root dedup. Signed with
    /// `private_key` so it passes signature verification end-to-end.
    fn create_signed_proposer_preferences_message(
        signer_id: OperatorId,
        private_key: &Rsa<Private>,
        proposal_slot: Slot,
        signing_root: Hash256,
    ) -> SignedSSVMessage {
        create_signed_proposer_preferences_message_with_kind(
            PartialSignatureKind::ProposerPreferences,
            signer_id,
            private_key,
            proposal_slot,
            signing_root,
        )
    }

    /// Shared single-entry builder for the two kinds riding `Role::ProposerPreferences`
    /// (`ProposerPreferences` and `RequestAuth`): same `MessageId` and envelope `proposal_slot`;
    /// only the declared `kind` differs. Delegates to `create_signed_role8_packet` with one
    /// entry for `ValidatorIndex(0)`, which is in the test committee's `validator_indices`.
    fn create_signed_proposer_preferences_message_with_kind(
        kind: PartialSignatureKind,
        signer_id: OperatorId,
        private_key: &Rsa<Private>,
        proposal_slot: Slot,
        signing_root: Hash256,
    ) -> SignedSSVMessage {
        create_signed_role8_packet(
            kind,
            signer_id,
            private_key,
            proposal_slot,
            &[(signing_root, ValidatorIndex(0))],
        )
    }

    /// One `PartialSignatureMessage` entry of a role-8 packet. The BLS partial signature is
    /// never checked by the validator, so it is left empty.
    fn role8_entry(
        signing_root: Hash256,
        signer: OperatorId,
        validator_index: ValidatorIndex,
    ) -> PartialSignatureMessage {
        PartialSignatureMessage {
            partial_signature: Signature::empty(),
            signing_root,
            signer,
            validator_index,
        }
    }

    /// Builds a signed role-8 packet of `kind` carrying one entry per
    /// `(signing_root, validator_index)` pair, in order. Every entry's inner `signer` is
    /// `signer_id`, which also signs the envelope, so a packet built here is internally
    /// consistent; `sign_role8_packet` takes hand-built entries for the inconsistent cases.
    /// An empty `entries` slice yields an empty packet.
    fn create_signed_role8_packet(
        kind: PartialSignatureKind,
        signer_id: OperatorId,
        private_key: &Rsa<Private>,
        proposal_slot: Slot,
        entries: &[(Hash256, ValidatorIndex)],
    ) -> SignedSSVMessage {
        let messages = entries
            .iter()
            .map(|(root, index)| role8_entry(*root, signer_id, *index))
            .collect();
        sign_role8_packet(kind, signer_id, private_key, proposal_slot, messages)
    }

    /// Wraps caller-built `messages` in a `PartialSignatureMessages` of `kind` on the role-8
    /// `MessageId` with envelope `proposal_slot`, and signs the envelope as `outer_signer` with
    /// `private_key`. The inner signers are whatever the caller put in `messages`, so this is
    /// the builder for packets whose inner signers drift or disagree with the envelope.
    fn sign_role8_packet(
        kind: PartialSignatureKind,
        outer_signer: OperatorId,
        private_key: &Rsa<Private>,
        proposal_slot: Slot,
        messages: Vec<PartialSignatureMessage>,
    ) -> SignedSSVMessage {
        let partial_sig_messages = PartialSignatureMessages {
            kind,
            slot: proposal_slot,
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::ProposerPreferences);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key.clone()).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        SignedSSVMessage::new(vec![signature], vec![outer_signer], ssv_msg, vec![]).unwrap()
    }

    /// Builds a ProposerPreferences packet whose RSA signature is produced with the WRONG key,
    /// so it fails `verify_message_signature`. Everything else (role, slot, signing_root,
    /// validator_index) is well-formed, so validation reaches — and fails at — the RSA check,
    /// which sits AFTER semantics/duty logic but BEFORE `update_for_partial_signature`. Used to
    /// prove a signature-invalid packet never poisons the per-kind role-8 root set.
    fn create_bad_signature_proposer_preferences_message(
        signer_id: OperatorId,
        wrong_key: &Rsa<Private>,
        proposal_slot: Slot,
        signing_root: Hash256,
    ) -> SignedSSVMessage {
        // Signs the whole packet with an unrelated key, so RSA verification fails against the
        // registered key
        create_signed_proposer_preferences_message(
            signer_id,
            wrong_key,
            proposal_slot,
            signing_root,
        )
    }

    /// Builds a semantically-invalid ProposerPreferences packet: the `validator_index` is not in
    /// the test committee's `validator_indices`, so `validate_partial_signature_message_semantics`
    /// rejects it with `ValidatorIndexMismatch` — again BEFORE `update_for_partial_signature`.
    /// Signed with `private_key` so the failure is purely the semantic one, not a signature error.
    fn create_semantically_invalid_proposer_preferences_message(
        signer_id: OperatorId,
        private_key: &Rsa<Private>,
        proposal_slot: Slot,
        signing_root: Hash256,
    ) -> SignedSSVMessage {
        // ValidatorIndex(999) is absent from the four-node test committee's validator_indices.
        const UNKNOWN_VALIDATOR_INDEX: ValidatorIndex = ValidatorIndex(999);

        let partial_sig_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::ProposerPreferences,
            slot: proposal_slot,
            messages: VariableList::new(vec![PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root,
                signer: signer_id,
                validator_index: UNKNOWN_VALIDATOR_INDEX,
            }])
            .unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::ProposerPreferences);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key.clone()).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        SignedSSVMessage::new(vec![signature], vec![signer_id], ssv_msg, vec![]).unwrap()
    }

    /// Builds a ProposerPreferences validation context whose wall clock currently reads
    /// `current_slot`, with `received_at` pinned to the start of that slot. When the packet's
    /// envelope `proposal_slot` equals `current_slot` the message is exactly on time; when
    /// `proposal_slot > current_slot` it is early by `(proposal_slot - current_slot)` slots.
    /// Genesis remains slot 0 so the SIP-94 §7 epoch boundary can be resolved. The Ethereum Gloas
    /// fork is active from epoch 0.
    fn create_proposer_preferences_context<'a>(
        signed_msg: &'a SignedSSVMessage,
        committee_info: &'a crate::CommitteeInfo,
        operator_pub_keys: &'a HashMap<OperatorId, Rsa<Public>>,
        current_slot: Slot,
    ) -> ValidationContext<'a, ManualSlotClock> {
        let now = SystemTime::now();
        let genesis = now - Duration::from_secs(current_slot.as_u64() * 12);
        let context = create_proposer_preferences_context_at(
            signed_msg,
            committee_info,
            operator_pub_keys,
            genesis,
            now,
        );
        context.slot_clock.set_slot(current_slot.as_u64());
        context
    }

    /// Slot duration used by the ProposerPreferences timing helpers/tests.
    const PROPOSER_PREFERENCES_SLOT_DURATION: Duration = Duration::from_secs(12);

    /// Builds a ProposerPreferences context anchored at genesis slot 0 (start = `genesis`),
    /// with `received_at` set explicitly. Lets the tight-TTL tests place `received_at` exactly
    /// at, and just past, the lateness deadline `slot_start(proposal_slot + LATE_SLOT_ALLOWANCE)
    /// + LATE_MESSAGE_MARGIN`. `slot_start(slot) = genesis + slot * slot_duration`.
    fn create_proposer_preferences_context_at<'a>(
        signed_msg: &'a SignedSSVMessage,
        committee_info: &'a crate::CommitteeInfo,
        operator_pub_keys: &'a HashMap<OperatorId, Rsa<Public>>,
        genesis: SystemTime,
        received_at: SystemTime,
    ) -> ValidationContext<'a, ManualSlotClock> {
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            genesis.duration_since(UNIX_EPOCH).unwrap(),
            PROPOSER_PREFERENCES_SLOT_DURATION,
        );

        ValidationContext {
            signed_ssv_message: signed_msg,
            committee_info,
            role: Role::ProposerPreferences,
            received_from: test_peer(),
            received_at,
            slots_per_epoch: SLOTS_PER_EPOCH_TEST,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys,
            fork_schedule: generate_fork_schedule(Fork::Boole),
            spec: spec_with_gloas(Some(0)),
        }
    }

    /// Start-of-slot time for a genesis-slot-0 clock: `genesis + slot * slot_duration`.
    fn proposer_preferences_slot_start(genesis: SystemTime, slot: u64) -> SystemTime {
        genesis + PROPOSER_PREFERENCES_SLOT_DURATION * (slot as u32)
    }

    #[test]
    fn test_proposer_preferences_rejected_before_gloas() {
        use crate::validate_role_for_fork;

        // Arrange: a ProposerPreferences packet plus a spec whose Gloas fork
        // activates at GLOAS_ACTIVATION_EPOCH. Slots before that epoch are pre-Gloas.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ProposerPreferences,
            PartialSignatureKind::ProposerPreferences,
            OperatorId(1),
            &private_key,
        );

        let mut validation_context = create_test_validation_context_with_fork(
            &signed_msg,
            &committee_info,
            Role::ProposerPreferences,
            &map,
            Some(generate_fork_schedule(Fork::Boole)),
        );
        validation_context.spec = spec_with_gloas(Some(GLOAS_ACTIVATION_EPOCH));

        // Act + Assert: slot 0 (epoch 0) is before Gloas activation → rejected.
        let pre_gloas_slot = Slot::new(0);
        let result = validate_role_for_fork(pre_gloas_slot, &validation_context);
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::RoleNotActiveBeforeEthFork {
                        minimum_fork: types::ForkName::Gloas,
                        ..
                    }
                )
            },
            "RoleNotActiveBeforeEthFork (ProposerPreferences pre-Gloas)",
        );

        // Boundary: the last slot of the epoch immediately before activation is
        // still pre-Gloas → rejected.
        let boundary_slot = Slot::new(GLOAS_ACTIVATION_EPOCH * SLOTS_PER_EPOCH_TEST - 1);
        let result = validate_role_for_fork(boundary_slot, &validation_context);
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::RoleNotActiveBeforeEthFork {
                        minimum_fork: types::ForkName::Gloas,
                        ..
                    }
                )
            },
            "RoleNotActiveBeforeEthFork (ProposerPreferences at activation boundary)",
        );

        // Post-Gloas: the first slot of the activation epoch passes the fork gate.
        let post_gloas_slot = Slot::new(GLOAS_ACTIVATION_EPOCH * SLOTS_PER_EPOCH_TEST);
        let result = validate_role_for_fork(post_gloas_slot, &validation_context);
        assert!(
            result.is_ok(),
            "Expected ProposerPreferences to pass the fork gate at Gloas activation, got: {result:?}"
        );

        // A spec where Gloas never activates rejects at every slot.
        validation_context.spec = spec_with_gloas(None);
        let result = validate_role_for_fork(post_gloas_slot, &validation_context);
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::RoleNotActiveBeforeEthFork {
                        minimum_fork: types::ForkName::Gloas,
                        ..
                    }
                )
            },
            "RoleNotActiveBeforeEthFork (ProposerPreferences, Gloas never activates)",
        );
    }

    /// Shared body for the two accepted-at-Gloas tests: a packet of `kind` on
    /// `Role::ProposerPreferences` must pass the full pipeline at/after Gloas activation.
    fn assert_role8_kind_accepted_at_gloas(kind: PartialSignatureKind) {
        // Arrange: at/after Gloas activation the role passes the full pipeline.
        let (committee_info, private_key, map) = four_node_committee_and_keypair();
        let signed_msg = create_signed_partial_sig_message(
            Role::ProposerPreferences,
            kind,
            OperatorId(1),
            &private_key,
        );

        // The signed packet's envelope slot is 1; send from slot 1 so timing is on-time.
        let validation_context =
            create_proposer_preferences_context(&signed_msg, &committee_info, &map, Slot::new(1));

        // Act
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Assert
        assert!(result.is_ok(), "Expected ok but got: {result:?}");
    }

    #[test]
    fn test_proposer_preferences_accepted_at_gloas() {
        assert_role8_kind_accepted_at_gloas(PartialSignatureKind::ProposerPreferences);
    }

    #[test]
    fn test_proposer_preferences_invalid_partial_sig_kind_rejected() {
        // Arrange: a packet declaring Role::ProposerPreferences but carrying a
        // non-ProposerPreferences kind must be rejected by the role/kind binding.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ProposerPreferences,
            PartialSignatureKind::PostConsensus, // Invalid for ProposerPreferences
            OperatorId(1),
            &private_key,
        );

        let validation_context =
            create_proposer_preferences_context(&signed_msg, &committee_info, &map, Slot::new(1));

        // Act
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::PartialSignatureTypeRoleMismatch),
            "PartialSignatureTypeRoleMismatch (ProposerPreferences kind mismatch)",
        );
    }

    #[test]
    fn test_proposer_preferences_within_ttl_accepted() {
        // Retargeted for the reworked TIGHT TTL. The envelope slot is now the duty's
        // `proposal_slot`, so lateness is measured from it with the short
        // `ttl = LATE_SLOT_ALLOWANCE` (2) bucket — NOT the old long
        // `slots_per_epoch + LATE_SLOT_ALLOWANCE` (34) bucket. Accepted through the exact
        // deadline `slot_start(proposal_slot + LATE_SLOT_ALLOWANCE) + LATE_MESSAGE_MARGIN`.
        //
        // The packet built by `create_signed_partial_sig_message` carries proposal_slot = 1.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ProposerPreferences,
            PartialSignatureKind::ProposerPreferences,
            OperatorId(1),
            &private_key,
        );

        const PROPOSAL_SLOT: u64 = 1;
        let genesis = SystemTime::now();
        // Deadline: last instant still accepted. `received_at` exactly at the deadline yields
        // zero lateness, which is `<= CLOCK_ERROR_TOLERANCE`, so it is accepted.
        let deadline =
            proposer_preferences_slot_start(genesis, PROPOSAL_SLOT + crate::LATE_SLOT_ALLOWANCE)
                + crate::LATE_MESSAGE_MARGIN;

        let validation_context = create_proposer_preferences_context_at(
            &signed_msg,
            &committee_info,
            &map,
            genesis,
            deadline, // received exactly at the deadline
        );

        // Act
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert
        assert!(
            result.is_ok(),
            "Expected ProposerPreferences at the tight-TTL deadline to be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_proposer_preferences_beyond_ttl_rejected() {
        // Retargeted for the reworked TIGHT TTL. One slot-duration past the deadline
        // `slot_start(proposal_slot + LATE_SLOT_ALLOWANCE) + LATE_MESSAGE_MARGIN` is late.
        // This is the explicit boundary partner of the accepted case above: the previous
        // long-bucket value (34 slots) would now be far past the tight deadline.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::ProposerPreferences,
            PartialSignatureKind::ProposerPreferences,
            OperatorId(1),
            &private_key,
        );

        const PROPOSAL_SLOT: u64 = 1;
        let genesis = SystemTime::now();
        let deadline =
            proposer_preferences_slot_start(genesis, PROPOSAL_SLOT + crate::LATE_SLOT_ALLOWANCE)
                + crate::LATE_MESSAGE_MARGIN;
        // One full slot past the deadline is unambiguously beyond CLOCK_ERROR_TOLERANCE.
        let received_at = deadline + PROPOSER_PREFERENCES_SLOT_DURATION;

        let validation_context = create_proposer_preferences_context_at(
            &signed_msg,
            &committee_info,
            &map,
            genesis,
            received_at,
        );

        // Act
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::LateSlotMessage { .. }),
            "LateSlotMessage (ProposerPreferences past tight TTL)",
        );
    }

    #[test]
    fn test_proposer_preferences_message_count_at_most_one() {
        // Arrange: ProposerPreferences is per-validator; a packet with two
        // PartialSignatureMessages trips the `> 1` per-packet bound.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        let messages: Vec<_> = (0..2)
            .map(|_| PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: OperatorId(1),
                validator_index: ValidatorIndex(0),
            })
            .collect();

        let partial_sig_messages = PartialSignatureMessages {
            kind: PartialSignatureKind::ProposerPreferences,
            slot: Slot::new(1),
            messages: VariableList::new(messages).unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::ProposerPreferences);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        let signed_msg =
            SignedSSVMessage::new(vec![signature], vec![OperatorId(1)], ssv_msg, vec![]).unwrap();

        let validation_context =
            create_proposer_preferences_context(&signed_msg, &committee_info, &map, Slot::new(1));

        // Act
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Assert
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyPartialSignatureMessages { limit: 1, .. }
                )
            },
            "TooManyPartialSignatureMessages (ProposerPreferences cap 1 per packet)",
        );
    }

    /// SIP-94 §7: both role-8 kinds share the proposal epoch's earliest arrival boundary.
    fn check_proposer_preferences_earliest_arrival(proposal_epoch: u64, before_boundary: bool) {
        // Arrange: test the first and last proposal slots in the same epoch.
        let (committee_info, private_key, map) = four_node_committee_and_keypair();
        let genesis = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let earliest_slot = proposal_epoch.saturating_sub(1) * SLOTS_PER_EPOCH_TEST;
        let boundary = proposer_preferences_slot_start(genesis, earliest_slot)
            - Duration::from_secs(1)
            - crate::CLOCK_ERROR_TOLERANCE;
        let received_at = if before_boundary {
            boundary - Duration::from_nanos(1)
        } else {
            boundary
        };
        for offset in [0, SLOTS_PER_EPOCH_TEST - 1] {
            for kind in [
                PartialSignatureKind::ProposerPreferences,
                PartialSignatureKind::RequestAuth,
            ] {
                let proposal_slot = Slot::new(proposal_epoch * SLOTS_PER_EPOCH_TEST + offset);
                let signed = create_signed_proposer_preferences_message_with_kind(
                    kind,
                    OperatorId(1),
                    &private_key,
                    proposal_slot,
                    Hash256::repeat_byte(1),
                );
                let context = create_proposer_preferences_context_at(
                    &signed,
                    &committee_info,
                    &map,
                    genesis,
                    received_at,
                );
                assert_eq!(context.spec.min_seed_lookahead.as_u64(), 1);
                let ring = crate::stored_slot_count(
                    Role::ProposerPreferences,
                    SLOTS_PER_EPOCH_TEST,
                    &context.spec,
                );

                // Act: validate through the complete partial-signature path.
                let result = validate_partial_signature_message(
                    context,
                    &mut DutyState::new(ring),
                    Arc::new(MockDutiesProvider::default()),
                );

                // Assert: the tolerance boundary is inclusive and one nanosecond earlier is Ignore,
                // so the margin widens the epoch-aligned bound once, not twice.
                if before_boundary {
                    let failure = result.expect_err("before the epoch-aligned boundary is early");
                    assert!(
                        matches!(failure, ValidationFailure::EarlySlotMessage { .. }),
                        "{kind:?} at {proposal_slot}: {failure:?}"
                    );
                    assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Ignore);
                } else {
                    assert!(result.is_ok(), "{kind:?} at {proposal_slot}: {result:?}");
                }
            }
        }
    }

    #[test]
    fn test_proposer_preferences_future_proposal_slot_within_allowance_accepted() {
        check_proposer_preferences_earliest_arrival(2, false);
    }

    #[test]
    fn test_proposer_preferences_future_proposal_slot_beyond_allowance_early() {
        check_proposer_preferences_earliest_arrival(2, true);
    }

    #[test]
    fn test_proposer_preferences_earliest_arrival_saturates_at_epoch_zero() {
        check_proposer_preferences_earliest_arrival(0, false);
        check_proposer_preferences_earliest_arrival(0, true);
    }

    #[test]
    fn test_other_roles_admit_early_message_margin() {
        // Arrange: timing validation reads the explicit role, slot, clock, and receipt time.
        let (committee_info, private_key, map) = four_node_committee_and_keypair();
        let genesis = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let slot = Slot::new(64);
        let signed = create_signed_proposer_preferences_message(
            OperatorId(1),
            &private_key,
            slot,
            Hash256::repeat_byte(1),
        );
        let slot_start = proposer_preferences_slot_start(genesis, slot.as_u64());
        // go-ssv parity (ssvlabs/ssv#2901): `clockErrorTolerance + earlyMessageMargin`.
        let bound = Duration::from_millis(1_050);
        for role in [
            Role::Committee,
            Role::Aggregator,
            Role::Proposer,
            Role::SyncCommittee,
            Role::ValidatorRegistration,
            Role::VoluntaryExit,
            Role::AggregatorCommittee,
            Role::PTCAttester,
        ] {
            for (earliness, accepted) in [(bound, true), (bound + Duration::from_nanos(1), false)] {
                let mut context = create_proposer_preferences_context_at(
                    &signed,
                    &committee_info,
                    &map,
                    genesis,
                    slot_start - earliness,
                );
                context.role = role;

                // Act: exercise the shared timing check for every slot-aligned role.
                let result = validate_slot_time(slot, &context);

                // Assert: the margin is inclusive and one nanosecond beyond it is Ignore.
                if accepted {
                    assert!(result.is_ok(), "{role:?} at {earliness:?}: {result:?}");
                } else {
                    let failure = result.expect_err("beyond the early margin is early");
                    assert!(
                        matches!(failure, ValidationFailure::EarlySlotMessage { .. }),
                        "{role:?} at {earliness:?}: {failure:?}"
                    );
                    assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Ignore);
                }
            }
        }
    }

    #[test]
    fn test_proposer_preferences_early_margin_does_not_extend_lateness() {
        // Arrange: both role-8 kinds retain the same proposal-slot deadline and clock tolerance.
        let (committee_info, private_key, map) = four_node_committee_and_keypair();
        let genesis = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let proposal_slot = Slot::new(64);
        let deadline = proposer_preferences_slot_start(
            genesis,
            proposal_slot.as_u64() + crate::LATE_SLOT_ALLOWANCE,
        ) + crate::LATE_MESSAGE_MARGIN
            + crate::CLOCK_ERROR_TOLERANCE;
        for kind in [
            PartialSignatureKind::ProposerPreferences,
            PartialSignatureKind::RequestAuth,
        ] {
            let signed = create_signed_proposer_preferences_message_with_kind(
                kind,
                OperatorId(1),
                &private_key,
                proposal_slot,
                Hash256::repeat_byte(1),
            );
            for (extra, accepted) in [(Duration::ZERO, true), (Duration::from_nanos(1), false)] {
                let context = create_proposer_preferences_context_at(
                    &signed,
                    &committee_info,
                    &map,
                    genesis,
                    deadline + extra,
                );
                let ring = crate::stored_slot_count(
                    Role::ProposerPreferences,
                    SLOTS_PER_EPOCH_TEST,
                    &context.spec,
                );

                // Act: validate the complete partial-signature path at the lateness boundary.
                let result = validate_partial_signature_message(
                    context,
                    &mut DutyState::new(ring),
                    Arc::new(MockDutiesProvider::default()),
                );

                // Assert: one nanosecond beyond the existing deadline still produces Ignore.
                if accepted {
                    assert!(result.is_ok(), "{kind:?} at deadline: {result:?}");
                } else {
                    let failure = result.expect_err("earliness margin must not extend lateness");
                    assert!(
                        matches!(failure, ValidationFailure::LateSlotMessage { .. }),
                        "{kind:?} beyond deadline: {failure:?}"
                    );
                    assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Ignore);
                }
            }
        }
    }

    #[test]
    fn test_non_proposer_preferences_future_slot_still_early() {
        // Regression pin: the epoch-aligned earliness allowance is STRICTLY role-scoped to
        // ProposerPreferences. A non-role-8 message (ValidatorRegistration) with a future envelope
        // slot must still be rejected as early, even one slot ahead, which is well inside
        // the ProposerPreferences allowance but beyond every other role's sub-slot early margin.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        // ValidatorRegistration packet whose envelope slot is 1.
        let signed_msg = create_signed_partial_sig_message(
            Role::ValidatorRegistration,
            PartialSignatureKind::ValidatorRegistration,
            OperatorId(1),
            &private_key,
        );

        // Clock currently reads slot 0, so the envelope slot 1 is one slot in the future.
        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(12),
        );
        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::ValidatorRegistration,
            received_from: test_peer(),
            received_at: now, // received at slot-0 start; envelope slot 1 is 12s early
            slots_per_epoch: SLOTS_PER_EPOCH_TEST,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &map,
            fork_schedule: generate_fork_schedule(Fork::Alan),
            spec: spec_with_gloas(None),
        };

        // Act
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::EarlySlotMessage { .. }),
            "EarlySlotMessage (non-ProposerPreferences role has no future-slot allowance)",
        );
    }

    // ============ Early-arrival margin on the proposer path (ssvlabs/ssv#3026) ============
    //
    // A sender whose clock runs fast emits a slot's RANDAO partial just before the slot starts
    // for everyone else. If peers Ignore it, RANDAO never reaches threshold and the block is
    // missed. Every slot-aligned role admits arrival up to `CLOCK_ERROR_TOLERANCE +
    // EARLY_MESSAGE_MARGIN` before its slot starts (ssvlabs/ssv#2901 parity); lateness is
    // unchanged.

    /// How early a fast sender's partials arrive in the ssvlabs/ssv#3026 scenario.
    const FAST_SENDER_EARLINESS: Duration = Duration::from_millis(150);
    /// First slot of an epoch past genesis, where `validate_beacon_duty` tolerates an unfetched
    /// proposer schedule for RANDAO.
    const EPOCH_START_PROPOSAL_SLOT: u64 = 2 * SLOTS_PER_EPOCH_TEST;
    /// A later slot of the same epoch, where `validate_beacon_duty` consults the proposer schedule.
    const MID_EPOCH_PROPOSAL_SLOT: u64 = EPOCH_START_PROPOSAL_SLOT + 1;
    const FIRST_SIGNER: OperatorId = OperatorId(1);
    const SECOND_SIGNER: OperatorId = OperatorId(2);

    /// Two committee operators with their own RSA keys, on the genesis-slot-0 clock of
    /// `create_proposer_preferences_context_at`. `duties` defaults to a mock that assigns the
    /// validator as proposer at every slot.
    struct ProposerFixture {
        committee_info: crate::CommitteeInfo,
        private_keys: HashMap<OperatorId, Rsa<Private>>,
        map: HashMap<OperatorId, Rsa<Public>>,
        genesis: SystemTime,
        duties: Arc<MockDutiesProvider>,
    }

    impl ProposerFixture {
        fn new() -> Self {
            let mut private_keys = HashMap::new();
            let mut map = HashMap::new();
            for signer in [FIRST_SIGNER, SECOND_SIGNER] {
                let (private_key, public_key) = generate_test_key_pair();
                private_keys.insert(signer, private_key);
                map.insert(signer, public_key);
            }
            Self {
                committee_info: create_committee_info(FOUR_NODE_COMMITTEE),
                private_keys,
                map,
                genesis: UNIX_EPOCH + Duration::from_secs(1_000_000),
                duties: Arc::new(MockDutiesProvider::default()),
            }
        }

        fn slot_start(&self, slot: u64) -> SystemTime {
            proposer_preferences_slot_start(self.genesis, slot)
        }

        /// Validates `signer`'s `Role::Proposer` packet of `kind` for `slot` through the complete
        /// partial-signature path against `duty_state`. The slot clock reads `received_at`, so
        /// the first-slot RANDAO tolerance sees the receipt instant.
        fn deliver(
            &self,
            duty_state: &mut DutyState,
            signer: OperatorId,
            kind: PartialSignatureKind,
            slot: u64,
            received_at: SystemTime,
        ) -> Result<ValidatedSSVMessage, ValidationFailure> {
            self.deliver_from(duty_state, signer, kind, slot, received_at, test_peer())
        }

        /// As `deliver`, with `received_from` as the peer that delivers the packet.
        fn deliver_from(
            &self,
            duty_state: &mut DutyState,
            signer: OperatorId,
            kind: PartialSignatureKind,
            slot: u64,
            received_at: SystemTime,
            received_from: PeerId,
        ) -> Result<ValidatedSSVMessage, ValidationFailure> {
            let signed = create_signed_partial_sig_message_at(
                Role::Proposer,
                kind,
                signer,
                &self.private_keys[&signer],
                Slot::new(slot),
            );
            let mut context = create_proposer_preferences_context_at(
                &signed,
                &self.committee_info,
                &self.map,
                self.genesis,
                received_at,
            );
            context.role = Role::Proposer;
            context.received_from = received_from;
            context
                .slot_clock
                .set_current_time(received_at.duration_since(UNIX_EPOCH).unwrap());
            validate_partial_signature_message(context, duty_state, self.duties.clone())
        }
    }

    /// An empty `DutyState` sized as production sizes the `Role::Proposer` ring.
    fn proposer_duty_state() -> DutyState {
        DutyState::new(crate::stored_slot_count(
            Role::Proposer,
            SLOTS_PER_EPOCH_TEST,
            &spec_with_gloas(Some(0)),
        ))
    }

    #[test]
    fn test_proposer_randao_from_fast_sender_clock_accepted() {
        // Arrange: the assigned proposer's RANDAO partial arrives while the wall clock still
        // reads the previous slot.
        let fixture = ProposerFixture::new();
        let received_at = fixture.slot_start(MID_EPOCH_PROPOSAL_SLOT) - FAST_SENDER_EARLINESS;

        // Act
        let result = fixture.deliver(
            &mut proposer_duty_state(),
            FIRST_SIGNER,
            PartialSignatureKind::RandaoPartialSig,
            MID_EPOCH_PROPOSAL_SLOT,
            received_at,
        );

        // Assert: Ignoring it at every peer keeps RANDAO below threshold and misses the block.
        assert!(
            result.is_ok(),
            "RANDAO {FAST_SENDER_EARLINESS:?} early must be relayed: {result:?}"
        );
    }

    #[test]
    fn test_proposer_first_slot_randao_from_fast_sender_clock_tolerates_unknown_epoch() {
        // Arrange: RANDAO for an epoch's first slot arrives while the wall clock reads the
        // previous epoch's last slot, before the new epoch's proposers are fetched. The mock also
        // denies the assignment, so only the first-slot RANDAO tolerance can admit it.
        let fixture = ProposerFixture {
            duties: Arc::new(MockDutiesProvider {
                epoch_known_for_proposers: false,
                validator_is_proposer: false,
                ..Default::default()
            }),
            ..ProposerFixture::new()
        };
        let received_at = fixture.slot_start(EPOCH_START_PROPOSAL_SLOT) - FAST_SENDER_EARLINESS;

        // Act
        let result = fixture.deliver(
            &mut proposer_duty_state(),
            FIRST_SIGNER,
            PartialSignatureKind::RandaoPartialSig,
            EPOCH_START_PROPOSAL_SLOT,
            received_at,
        );

        // Assert
        assert!(
            result.is_ok(),
            "first-slot RANDAO {FAST_SENDER_EARLINESS:?} early must be relayed: {result:?}"
        );
    }

    #[test]
    fn test_proposer_early_next_slot_randao_slot_advance_is_per_signer() {
        // Arrange: one shared state; the validator proposes at N and N + 1, and every packet
        // arrives `FAST_SENDER_EARLINESS` before N + 1 starts, i.e. late in slot N.
        let fixture = ProposerFixture::new();
        let mut duty_state = proposer_duty_state();
        let slot_n = MID_EPOCH_PROPOSAL_SLOT;
        let received_at = fixture.slot_start(slot_n + 1) - FAST_SENDER_EARLINESS;
        let mut deliver =
            |signer, kind, slot| fixture.deliver(&mut duty_state, signer, kind, slot, received_at);

        // Act: the first signer's N + 1 RANDAO lands before its slot-N post-consensus; the
        // second signer's arrive in order.
        let first_early_randao = deliver(
            FIRST_SIGNER,
            PartialSignatureKind::RandaoPartialSig,
            slot_n + 1,
        );
        let first_post = deliver(FIRST_SIGNER, PartialSignatureKind::PostConsensus, slot_n);
        let second_post = deliver(SECOND_SIGNER, PartialSignatureKind::PostConsensus, slot_n);
        let second_early_randao = deliver(
            SECOND_SIGNER,
            PartialSignatureKind::RandaoPartialSig,
            slot_n + 1,
        );

        // Assert: the early RANDAO is accepted in either order. Accepting it advances only that
        // signer, so its later slot-N packet is Ignore (as in ssvlabs/ssv#2901) while the other
        // signer's is not.
        assert!(first_early_randao.is_ok(), "{first_early_randao:?}");
        let failure = first_post.expect_err("the first signer already advanced to N + 1");
        assert!(
            matches!(failure, ValidationFailure::SlotAlreadyAdvanced { .. }),
            "{failure:?}"
        );
        assert_eq!(MessageAcceptance::from(&failure), MessageAcceptance::Ignore);
        assert!(second_post.is_ok(), "{second_post:?}");
        assert!(second_early_randao.is_ok(), "{second_early_randao:?}");
    }

    // ============ Peer-aware repeat verdicts ============
    //
    // A second packet of an already accepted phase is the delivering peer's fault only if that
    // peer delivered the accepted one. From any other peer it is an honest relay.

    /// The proposer's RANDAO and post-consensus packets for one slot each arrive several times
    /// through the complete partial-signature path, against one `DutyState`. The deliveries
    /// differ only in the peer: the first copy is accepted, a copy from another peer is an
    /// honest relay (Ignore), and a second copy from the peer that delivered the first is that
    /// peer's fault (Reject).
    #[test]
    fn test_partial_signature_repeat_verdict_depends_on_delivering_peer() {
        // Arrange: on-time packets for one proposal slot and one shared state.
        let fixture = ProposerFixture::new();
        let mut duty_state = proposer_duty_state();
        let received_at = fixture.slot_start(MID_EPOCH_PROPOSAL_SLOT);
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());

        for kind in [
            PartialSignatureKind::RandaoPartialSig,
            PartialSignatureKind::PostConsensus,
        ] {
            let mut deliver = |received_from| {
                fixture.deliver_from(
                    &mut duty_state,
                    FIRST_SIGNER,
                    kind,
                    MID_EPOCH_PROPOSAL_SLOT,
                    received_at,
                    received_from,
                )
            };

            // Act
            let first = deliver(peer_a);
            let relayed = deliver(peer_b);
            let relayed_again = deliver(peer_b);
            let repeated = deliver(peer_a);

            // Assert: an ignored relay is not recorded, so relaying twice stays an honest relay.
            assert!(first.is_ok(), "first copy of {kind:?}: {first:?}");
            for relayed in [relayed, relayed_again] {
                assert_validation_error(
                    relayed,
                    |failure| {
                        matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. })
                            && MessageAcceptance::from(failure) == MessageAcceptance::Ignore
                    },
                    &format!("RelayedDuplicateMessage as Ignore ({kind:?} from another peer)"),
                );
            }
            assert_validation_error(
                repeated,
                |failure| {
                    matches!(
                        failure,
                        ValidationFailure::InvalidPartialSignatureTypeCount { .. }
                    ) && MessageAcceptance::from(failure) == MessageAcceptance::Reject
                },
                &format!(
                    "InvalidPartialSignatureTypeCount as Reject ({kind:?} from the delivering peer)"
                ),
            );
        }
    }

    // ============ ProposerPreferences dedup criteria (#1131, #1254) ============
    //
    // Each test below pins one branch of the classification in
    // `DutyState::update_for_partial_signature` (SIP-94 §7: repetition does not prove peer
    // fault, so the verdict is peer-agnostic):
    //   - root present -> `RelayedDuplicateMessage` (Ignore)
    //   - root absent & set at cap -> `TooManyDistinctSigningRoots` (Ignore)
    //   - otherwise insert + Accept
    // Membership is checked before capacity, so a recorded root always wins over the cap. The
    // set is populated ONLY on accept (after RSA verify + semantics).

    /// A shared `MessageId`/operator/proposal_slot keeps every packet in these tests targeting the
    /// SAME per-kind role-8 root set, so classification depends only on whether the root is
    /// already recorded there.
    const DEDUP_SIGNER: OperatorId = OperatorId(1);

    /// Invariant fixture state shared by every role-8 dedup delivery: the four-node committee,
    /// its operator keypair and pubkey map, and the one `proposal_slot` all packets target.
    /// Tests own their `DutyState` (some assert across deliveries), so `deliver` names only
    /// what varies per packet: the declared kind and the signing root.
    struct Role8Fixture {
        committee_info: crate::CommitteeInfo,
        private_key: Rsa<Private>,
        map: HashMap<OperatorId, Rsa<Public>>,
        proposal_slot: Slot,
    }

    impl Role8Fixture {
        fn new() -> Self {
            let (committee_info, private_key, map) = four_node_committee_and_keypair();
            Self {
                committee_info,
                private_key,
                map,
                proposal_slot: Slot::new(1),
            }
        }

        /// Signs, contextualizes, and validates one role-8 packet of `kind` for `root`
        /// against `duty_state`. Centralizes the repeated construction so
        /// each criteria test reads as a sequence of deliveries. A RequestAuth packet (kind
        /// selector 9, SSZ u64) is identical to a ProposerPreferences one except for the
        /// declared kind (SIP-94: both ride `Role::ProposerPreferences`).
        fn deliver(
            &self,
            duty_state: &mut DutyState,
            kind: PartialSignatureKind,
            root: Hash256,
        ) -> Result<ValidatedSSVMessage, ValidationFailure> {
            let signed = create_signed_proposer_preferences_message_with_kind(
                kind,
                DEDUP_SIGNER,
                &self.private_key,
                self.proposal_slot,
                root,
            );
            self.deliver_packet(duty_state, signed)
        }

        /// Signs one multi-entry role-8 packet of `kind` carrying `roots` in order, every entry
        /// for `ValidatorIndex(0)`, with the fixture's key as `DEDUP_SIGNER`. Not delivered, so a
        /// test can route it through a non-default context (e.g. a pre-Gloas spec).
        fn batch_packet(&self, kind: PartialSignatureKind, roots: &[Hash256]) -> SignedSSVMessage {
            let entries: Vec<_> = roots
                .iter()
                .map(|root| (*root, ValidatorIndex(0)))
                .collect();
            create_signed_role8_packet(
                kind,
                DEDUP_SIGNER,
                &self.private_key,
                self.proposal_slot,
                &entries,
            )
        }

        /// Signs and validates one multi-entry role-8 packet of `kind` carrying `roots`
        /// (see `batch_packet`) against `duty_state`.
        fn deliver_batch(
            &self,
            duty_state: &mut DutyState,
            kind: PartialSignatureKind,
            roots: &[Hash256],
        ) -> Result<ValidatedSSVMessage, ValidationFailure> {
            self.deliver_packet(duty_state, self.batch_packet(kind, roots))
        }

        /// Validates a hand-built `signed` role-8 packet against `duty_state` under the
        /// fixture's committee, at the fixture's `proposal_slot`.
        fn deliver_packet(
            &self,
            duty_state: &mut DutyState,
            signed: SignedSSVMessage,
        ) -> Result<ValidatedSSVMessage, ValidationFailure> {
            self.deliver_packet_with_committee(duty_state, signed, &self.committee_info)
        }

        /// As `deliver_packet`, but under a caller-supplied `committee_info` (e.g. one whose
        /// `validator_indices` is empty, the "no local metadata yet" view).
        fn deliver_packet_with_committee(
            &self,
            duty_state: &mut DutyState,
            signed: SignedSSVMessage,
            committee_info: &crate::CommitteeInfo,
        ) -> Result<ValidatedSSVMessage, ValidationFailure> {
            let context = create_proposer_preferences_context(
                &signed,
                committee_info,
                &self.map,
                self.proposal_slot,
            );
            validate_partial_signature_message(
                context,
                duty_state,
                Arc::new(MockDutiesProvider::default()),
            )
        }
    }

    /// Asserts that `result` failed with the Ignore-class `TooManyDistinctSigningRoots`,
    /// the verdict for a distinct signing root beyond the per-kind cap. `context` names the
    /// scenario for the failure message.
    fn assert_too_many_roots<T>(result: Result<T, ValidationFailure>, context: &str) {
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyDistinctSigningRoots { .. }
                )
            },
            context,
        );
    }

    /// Fills all 32 bytes with `tag`, so distinct tags give distinct signing roots.
    fn dedup_root(tag: u8) -> Hash256 {
        Hash256::from([tag; 32])
    }

    /// One distinct signing root per tag in `tags`, in order (see `dedup_root`).
    fn dedup_roots(tags: std::ops::Range<u8>) -> Vec<Hash256> {
        tags.map(dedup_root).collect()
    }

    // ---- Criterion 1: first delivery of a root is accepted. ----
    #[test]
    fn test_proposer_preferences_first_root_accepted() {
        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Act: root R is delivered for the first time.
        let result = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            dedup_root(0xA1),
        );

        // Assert
        assert!(
            result.is_ok(),
            "Expected first delivery of root R to be accepted, got: {result:?}"
        );
    }

    // ---- Criterion 2: any repeat of a recorded root -> RelayedDuplicateMessage (Ignore). ----
    #[test]
    fn test_proposer_preferences_repeat_root_ignored_as_relayed_duplicate() {
        // Arrange
        let fixture = Role8Fixture::new();
        let root = dedup_root(0xA2);
        let mut duty_state = DutyState::new(64);

        let first = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            root,
        );
        assert!(
            first.is_ok(),
            "Setup: first delivery must be accepted, got: {first:?}"
        );

        // Act: the SAME root R is delivered again.
        let repeat = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            root,
        );

        // Assert: a repeat of a recorded root is not spam (SIP-94 §7) ->
        // RelayedDuplicateMessage, which maps to Ignore (NOT Reject).
        assert_validation_error(
            repeat,
            |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
            "RelayedDuplicateMessage (repeat of recorded root R)",
        );
        assert!(
            matches!(
                MessageAcceptance::from(&ValidationFailure::RelayedDuplicateMessage {
                    got: String::new()
                }),
                MessageAcceptance::Ignore
            ),
            "RelayedDuplicateMessage must map to Ignore"
        );

        // Act 2: a further repeat of the same root is still the same Ignore-class duplicate;
        // repeats never escalate to Reject no matter how often the root is redelivered.
        let repeat_again = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            root,
        );
        assert_validation_error(
            repeat_again,
            |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
            "RelayedDuplicateMessage (second repeat of recorded root R is still Ignore)",
        );
    }

    // ---- Criterion 3: cap distinct roots accepted; one more -> TooManyDistinctSigningRoots. ----
    #[test]
    fn test_proposer_preferences_distinct_root_cap_then_over_cap_ignored() {
        use crate::duty_state::MAX_PROPOSER_PREFERENCES_DISTINCT_ROOTS as CAP;

        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Act + Assert: CAP distinct roots, all accepted.
        for i in 0..CAP {
            let result = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::ProposerPreferences,
                dedup_root(i as u8),
            );
            assert!(
                result.is_ok(),
                "Expected distinct root #{i} (within cap {CAP}) to be accepted, got: {result:?}"
            );
        }

        // Act: one MORE distinct root (never seen) exceeds the cap.
        let over_cap = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            dedup_root(CAP as u8),
        );

        // Assert: over-cap distinct root -> TooManyDistinctSigningRoots (Ignore).
        assert_too_many_roots(
            over_cap,
            "TooManyDistinctSigningRoots (5th distinct root exceeds cap of 4)",
        );

        // Act 2: the SAME over-cap root retried. SIP-94 §7: roots from
        // IGNORE'd messages MUST NOT be recorded, so the retry must hit the capacity branch
        // again (`TooManyDistinctSigningRoots`), NOT the membership branch
        // (`RelayedDuplicateMessage`), which would prove the rejected root had been recorded.
        let over_cap_retry = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            dedup_root(CAP as u8),
        );
        assert_too_many_roots(
            over_cap_retry,
            "TooManyDistinctSigningRoots (retried 5th root was never recorded)",
        );
    }

    // ---- Criterion 4: with cap full, membership classification still wins over the cap. ----
    #[test]
    fn test_proposer_preferences_full_cap_membership_precedes_capacity() {
        use crate::duty_state::MAX_PROPOSER_PREFERENCES_DISTINCT_ROOTS as CAP;

        // Arrange: fill the set to exactly CAP; a later resend of root 0 must classify as a
        // recorded-root repeat.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        for i in 0..CAP {
            let result = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::ProposerPreferences,
                dedup_root(i as u8),
            );
            assert!(
                result.is_ok(),
                "Setup: distinct root #{i} within cap {CAP} must be accepted, got: {result:?}"
            );
        }

        // Act + Assert: a resend of the already-seen root 0, while the set is FULL, is
        // RelayedDuplicateMessage (Ignore): membership is checked before capacity, so the
        // verdict is the recorded-root Ignore, not TooManyDistinctSigningRoots.
        let repeat = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            dedup_root(0),
        );
        assert_validation_error(
            repeat,
            |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
            "RelayedDuplicateMessage (full cap: resend Ignore, membership beats capacity)",
        );
    }

    // ---- Criterion 5: signature-invalid and semantics-invalid packets never poison the root
    // set. ----
    #[test]
    fn test_proposer_preferences_invalid_packets_do_not_poison_root_set() {
        // Arrange: the fixture holds the committee operator's real key. `wrong_key` is
        // an unrelated key used to forge a signature that fails RSA verification.
        let fixture = Role8Fixture::new();
        let (wrong_key, _wrong_public) = generate_test_key_pair();
        let root = dedup_root(0xC6);
        let mut duty_state = DutyState::new(64);

        // Act 1: an RSA-invalid packet for root R goes through the FULL validation path.
        let bad_sig_msg = create_bad_signature_proposer_preferences_message(
            DEDUP_SIGNER,
            &wrong_key,
            fixture.proposal_slot,
            root,
        );
        let bad_sig_context = create_proposer_preferences_context(
            &bad_sig_msg,
            &fixture.committee_info,
            &fixture.map,
            fixture.proposal_slot,
        );
        let bad_sig_result = validate_partial_signature_message(
            bad_sig_context,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );
        assert_validation_error(
            bad_sig_result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::SignatureVerificationFailed { .. }
                )
            },
            "SignatureVerificationFailed (forged signature for root R)",
        );

        // Act 2: a semantically-invalid packet (unknown validator_index) for the same root R.
        let bad_semantics_msg = create_semantically_invalid_proposer_preferences_message(
            DEDUP_SIGNER,
            &fixture.private_key,
            fixture.proposal_slot,
            root,
        );
        let bad_semantics_context = create_proposer_preferences_context(
            &bad_semantics_msg,
            &fixture.committee_info,
            &fixture.map,
            fixture.proposal_slot,
        );
        let bad_semantics_result = validate_partial_signature_message(
            bad_semantics_context,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );
        assert_validation_error(
            bad_semantics_result,
            |failure| matches!(failure, ValidationFailure::ValidatorIndexMismatch),
            "ValidatorIndexMismatch (unknown validator_index for root R)",
        );

        // Assert: neither invalid packet populated the role-8 root set, so an honest first
        // delivery of root R is ACCEPTED (not falsely classified as a duplicate).
        let honest = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            root,
        );
        assert!(
            honest.is_ok(),
            "Expected honest first delivery of root R after invalid packets to be accepted \
             (set must not be poisoned), got: {honest:?}"
        );
    }

    // ==================== RequestAuth tests (#1277) ====================
    //
    // RequestAuth (kind selector 9, SSZ u64) is the SECOND kind riding `Role::ProposerPreferences`
    // (SIP-94): same MessageId/topic, envelope `proposal_slot`, fork gate, and per-packet cap
    // as ProposerPreferences, but its per-`proposal_slot` signing-root dedup runs against its
    // OWN `request_auth` root set budgeted at `MAX_REQUEST_AUTH_DISTINCT_ROOTS` (one auth root
    // per configured builder entry), independent of the preferences budget. The role-keyed
    // rules (fork gate, TTL, proposer-assignment arm, one-message cap) are already pinned by
    // the kind-8 tests above; these tests pin only what kind 9 adds.

    #[test]
    fn test_request_auth_accepted_at_gloas() {
        // A kind-9 packet passes the full pipeline at/after Gloas activation, exactly like
        // its kind-8 sibling.
        assert_role8_kind_accepted_at_gloas(PartialSignatureKind::RequestAuth);
    }

    #[test]
    fn test_request_auth_kind_binds_only_proposer_preferences_role() {
        // RequestAuth rides Role::ProposerPreferences as its second kind; every other role
        // must reject it. Mapping to ValidationFailure::PartialSignatureTypeRoleMismatch is
        // covered end-to-end by test_partial_signature_message_with_invalid_type_for_role.
        //
        // `Role`'s `strum::EnumIter` derive is `#[cfg_attr(test, ...)]` in ssv_types, so it is
        // not available from this crate's tests; sweep an explicit list instead. Keep it in
        // sync with the `Role` enum.
        let all_roles = [
            Role::Committee,
            Role::Aggregator,
            Role::Proposer,
            Role::SyncCommittee,
            Role::ValidatorRegistration,
            Role::VoluntaryExit,
            Role::AggregatorCommittee,
            Role::PTCAttester,
            Role::ProposerPreferences,
        ];
        // Compile-time guard tied to `all_roles` above: adding a `Role` variant breaks this
        // match, forcing the array (and thus the sweep) to be extended rather than silently
        // narrowing it.
        fn _role_list_is_exhaustive(r: Role) {
            match r {
                Role::Committee
                | Role::Aggregator
                | Role::Proposer
                | Role::SyncCommittee
                | Role::ValidatorRegistration
                | Role::VoluntaryExit
                | Role::AggregatorCommittee
                | Role::PTCAttester
                | Role::ProposerPreferences => {}
            }
        }
        for role in all_roles {
            assert_eq!(
                partial_signature_type_matches_role(PartialSignatureKind::RequestAuth, role),
                matches!(role, Role::ProposerPreferences),
                "RequestAuth must bind Role::ProposerPreferences and no other role (got {role:?})"
            );
        }

        // ProposerPreferences still admits its original kind too.
        assert!(partial_signature_type_matches_role(
            PartialSignatureKind::ProposerPreferences,
            Role::ProposerPreferences,
        ));
    }

    #[test]
    fn test_request_auth_root_cap_enforced() {
        // The kind-9 distinct-root set for one (validator, operator, proposal_slot) is capped
        // at `MAX_REQUEST_AUTH_DISTINCT_ROOTS` (referenced, never hardcoded). Feeding exactly
        // that many distinct roots all pass; one more distinct root is an Ignore-class
        // `TooManyDistinctSigningRoots`; retrying it fails the same way (roots from IGNORE'd
        // messages are never recorded); and with the set full, a repeat of an accepted root is
        // `RelayedDuplicateMessage` (membership is checked before capacity).
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Feed `CAP` distinct roots; all must be accepted.
        for i in 0..CAP {
            let result = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::RequestAuth,
                dedup_root(i as u8),
            );
            assert!(
                result.is_ok(),
                "Expected distinct root #{i} (within cap {CAP}) to be accepted, got: {result:?}"
            );
        }

        // One more distinct root exceeds the cap and is rejected as an Ignore.
        let over_cap = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            dedup_root(CAP as u8),
        );
        assert_too_many_roots(
            over_cap,
            "TooManyDistinctSigningRoots (RequestAuth distinct-root cap exceeded)",
        );

        // The SAME over-cap root retried must hit the capacity branch again
        // (`TooManyDistinctSigningRoots`), NOT the membership branch
        // (`RelayedDuplicateMessage`), which would prove the rejected root had been recorded.
        let over_cap_retry = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            dedup_root(CAP as u8),
        );
        assert_too_many_roots(
            over_cap_retry,
            "TooManyDistinctSigningRoots (retried over-cap root was never recorded)",
        );

        // While the set is exactly full, a repeat of the FIRST already-seen root must be the
        // Ignore-class `RelayedDuplicateMessage` — membership takes precedence over the cap.
        let full_cap_repeat = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            dedup_root(0),
        );
        assert_validation_error(
            full_cap_repeat,
            |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
            "RelayedDuplicateMessage (already-seen root takes precedence over cap)",
        );
    }

    #[test]
    fn test_request_auth_and_proposer_preferences_budgets_independent() {
        // SIP-94 §7: budgets are tracked per partial-signature kind; neither consumes the
        // other. At ONE (MessageId, signer, proposal_slot), interleave kind-8 and kind-9
        // packets: each kind keeps accepting distinct roots until ITS OWN cap is hit,
        // regardless of the other kind's consumption.
        use crate::duty_state::{
            MAX_PROPOSER_PREFERENCES_DISTINCT_ROOTS as PREF_CAP,
            MAX_REQUEST_AUTH_DISTINCT_ROOTS as REQ_CAP,
        };
        // The interleave below alternates kinds up to the smaller (preferences) cap, then
        // continues with kind 9 alone (one cross-kind root plus fresh ones) up to the larger
        // (request-auth) cap.
        const _: () = assert!(PREF_CAP < REQ_CAP);

        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Disjoint tag spaces keep the two kinds' roots distinct, so an acceptance can only
        // come from the kind's own budget, never from cross-kind membership.
        let pref_root = |i: usize| dedup_root(0x80 + i as u8);
        let req_root = |i: usize| dedup_root(i as u8);

        // Alternate kinds: kind-8 roots 1..=PREF_CAP and kind-9 roots 1..=PREF_CAP all accept.
        for i in 0..PREF_CAP {
            let pref = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::ProposerPreferences,
                pref_root(i),
            );
            assert!(
                pref.is_ok(),
                "Expected kind-8 distinct root #{i} (within cap {PREF_CAP}) to be accepted, \
                 got: {pref:?}"
            );

            let req = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::RequestAuth,
                req_root(i),
            );
            assert!(
                req.is_ok(),
                "Expected kind-9 distinct root #{i} (within cap {REQ_CAP}) to be accepted, \
                 got: {req:?}"
            );
        }

        // The next distinct kind-8 root exceeds the preferences cap...
        let pref_over = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            pref_root(PREF_CAP),
        );
        assert_too_many_roots(
            pref_over,
            "TooManyDistinctSigningRoots (kind-8 cap hit despite kind-9 headroom)",
        );

        // Membership is per-kind too: a root recorded under kind 8 is NOT a duplicate under
        // kind 9, so delivering it as kind 9 (with kind-9 headroom left) is ACCEPTED, not
        // `RelayedDuplicateMessage` — even though the kind-8 budget that recorded it is spent.
        let cross_kind = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            pref_root(0),
        );
        assert!(
            cross_kind.is_ok(),
            "Expected a recorded kind-8 root to be accepted as a fresh kind-9 root \
             (membership is per-kind), got: {cross_kind:?}"
        );

        // ...while further distinct kind-9 roots still accept up to ITS cap: the exhausted
        // kind-8 budget consumed nothing from the kind-9 one. (The cross-kind acceptance
        // above consumed one kind-9 slot, hence the range stops one short of REQ_CAP.)
        for i in PREF_CAP..(REQ_CAP - 1) {
            let req = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::RequestAuth,
                req_root(i),
            );
            assert!(
                req.is_ok(),
                "Expected kind-9 distinct root #{i} (within cap {REQ_CAP}) to be accepted \
                 after the kind-8 cap was hit, got: {req:?}"
            );
        }

        // The next distinct kind-9 root then exceeds ITS cap.
        let req_over = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            req_root(REQ_CAP),
        );
        assert_too_many_roots(
            req_over,
            "TooManyDistinctSigningRoots (kind-9 cap hit on its own budget)",
        );
    }

    // ==================== RequestAuth batched packets ====================
    //
    // A RequestAuth packet may carry several entries, one per configured builder entry (the
    // proposed SIP-94 §5/§7 amendment), so it is the one validator-scoped (role, kind) pair
    // exempt from the one-entry rule. These tests pin what that exemption adds:
    //   - packet shape: raw entry count bounded by `MAX_REQUEST_AUTH_DISTINCT_ROOTS` (Reject),
    //     empty packets still `NoPartialSignatureMessages`, kind 8 keeps its cap of 1;
    //   - packet-internal consistency: one inner signer matching the envelope
    //     (`InconsistentSigners`) and one validator index across entries
    //     (`InconsistentValidatorIndices`, Reject), the latter checked before the
    //     metadata-dependent membership loop and independent of the local validator view;
    //   - set-based budget in `update_for_partial_signature`: P = the packet's distinct roots, N =
    //     P minus the recorded set R. N empty is `RelayedDuplicateMessage`; |R| + |N| over the cap
    //     is `TooManyDistinctSigningRoots` recording nothing; otherwise all of N is recorded. Roots
    //     repeated within a packet count once, recorded roots cost nothing, and a packet rejected
    //     before the budget (bad signature) records nothing.

    // ---- Packet shape ----

    #[test]
    fn test_request_auth_two_entry_packet_accepted() {
        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Act: one RequestAuth packet carrying two distinct auth roots.
        let result = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &[dedup_root(0xA1), dedup_root(0xA2)],
        );

        // Assert
        assert!(
            result.is_ok(),
            "Expected a two-entry RequestAuth packet to be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_request_auth_eight_entry_packet_accepted() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Act 1: a packet with exactly CAP distinct roots fills the budget in one delivery.
        let full = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &dedup_roots(0..CAP as u8),
        );

        // Assert 1
        assert!(
            full.is_ok(),
            "Expected a RequestAuth packet with exactly {CAP} distinct roots to be accepted, \
             got: {full:?}"
        );

        // Act 2 + Assert 2: the budget is exactly full, so one further distinct root is over
        // cap.
        let over = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            dedup_root(CAP as u8),
        );
        assert_too_many_roots(
            over,
            "TooManyDistinctSigningRoots (budget exactly full after one CAP-entry packet)",
        );
    }

    #[test]
    fn test_request_auth_empty_packet_rejected() {
        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Act: a RequestAuth packet with no entries at all.
        let result = fixture.deliver_batch(&mut duty_state, PartialSignatureKind::RequestAuth, &[]);

        // Assert: the batch exemption does not admit an empty packet.
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::NoPartialSignatureMessages),
            "NoPartialSignatureMessages (empty RequestAuth packet)",
        );
    }

    #[test]
    fn test_request_auth_nine_entry_packet_rejected() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let roots = dedup_roots(0..(CAP + 1) as u8);

        // Act: CAP + 1 distinct roots in one packet exceed the raw entry bound.
        let result =
            fixture.deliver_batch(&mut duty_state, PartialSignatureKind::RequestAuth, &roots);

        // Assert: Reject-class, reporting the raw count against the RequestAuth limit.
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyPartialSignatureMessages { got, limit }
                        if *got == CAP + 1 && *limit == CAP
                )
            },
            "TooManyPartialSignatureMessages { got: CAP + 1, limit: CAP } (nine-entry packet)",
        );

        // The rejected packet recorded nothing: its first root delivered singly is a fresh
        // accept, not RelayedDuplicateMessage.
        let first_singly =
            fixture.deliver(&mut duty_state, PartialSignatureKind::RequestAuth, roots[0]);
        assert!(
            first_singly.is_ok(),
            "Expected the first root of the rejected packet to be accepted singly (nothing \
             recorded), got: {first_singly:?}"
        );
    }

    #[test]
    fn test_request_auth_nine_raw_entries_with_repeated_roots_rejected() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange: CAP + 1 raw entries alternating between only two distinct roots.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let roots: Vec<Hash256> = (0..CAP + 1)
            .map(|i| dedup_root(0xA0 + (i % 2) as u8))
            .collect();

        // Act
        let result =
            fixture.deliver_batch(&mut duty_state, PartialSignatureKind::RequestAuth, &roots);

        // Assert: the raw entry bound counts entries, not distinct roots.
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyPartialSignatureMessages { got, limit }
                        if *got == CAP + 1 && *limit == CAP
                )
            },
            "TooManyPartialSignatureMessages { got: CAP + 1, limit: CAP } (raw count, two \
             distinct roots)",
        );
    }

    #[test]
    fn test_proposer_preferences_two_entries_same_root_still_rejected() {
        // Arrange: kind 8 on the same role, two entries carrying the SAME root.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let root = dedup_root(0xB1);

        // Act
        let result = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            &[root, root],
        );

        // Assert: the RequestAuth exemption did not leak to kind 8, even when the roots repeat.
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::TooManyPartialSignatureMessages { got: 2, limit: 1 }
                )
            },
            "TooManyPartialSignatureMessages { limit: 1 } (kind 8 keeps the one-entry rule)",
        );
    }

    // ---- Packet-internal consistency ----

    #[test]
    fn test_request_auth_batch_inner_signer_drift_rejected() {
        // Arrange: two entries whose inner signers differ (the first matches the envelope).
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let signed = sign_role8_packet(
            PartialSignatureKind::RequestAuth,
            DEDUP_SIGNER,
            &fixture.private_key,
            fixture.proposal_slot,
            vec![
                role8_entry(dedup_root(0xC1), DEDUP_SIGNER, ValidatorIndex(0)),
                role8_entry(dedup_root(0xC2), OperatorId(2), ValidatorIndex(0)),
            ],
        );

        // Act
        let result = fixture.deliver_packet(&mut duty_state, signed);

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::InconsistentSigners),
            "InconsistentSigners (second entry's inner signer differs from the first)",
        );
    }

    #[test]
    fn test_request_auth_batch_inner_signer_disagrees_with_outer_rejected() {
        // Arrange: both entries agree on inner signer OperatorId(2), but the envelope is signed
        // by DEDUP_SIGNER (OperatorId(1)).
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let signed = sign_role8_packet(
            PartialSignatureKind::RequestAuth,
            DEDUP_SIGNER,
            &fixture.private_key,
            fixture.proposal_slot,
            vec![
                role8_entry(dedup_root(0xC3), OperatorId(2), ValidatorIndex(0)),
                role8_entry(dedup_root(0xC4), OperatorId(2), ValidatorIndex(0)),
            ],
        );

        // Act
        let result = fixture.deliver_packet(&mut duty_state, signed);

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::InconsistentSigners),
            "InconsistentSigners (uniform inner signer disagrees with the envelope signer)",
        );
    }

    #[test]
    fn test_request_auth_batch_mixed_validator_indices_rejected_with_metadata() {
        // Arrange: two entries naming two validator indices, BOTH present in the committee's
        // validator_indices, so membership alone would have passed.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let signed = create_signed_role8_packet(
            PartialSignatureKind::RequestAuth,
            DEDUP_SIGNER,
            &fixture.private_key,
            fixture.proposal_slot,
            &[
                (dedup_root(0xD1), ValidatorIndex(0)),
                (dedup_root(0xD2), ValidatorIndex(123)),
            ],
        );

        // Act
        let result = fixture.deliver_packet(&mut duty_state, signed);

        // Assert: a packet names one validator; two indices is a Reject.
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::InconsistentValidatorIndices),
            "InconsistentValidatorIndices (two known indices in one RequestAuth packet)",
        );
    }

    #[test]
    fn test_request_auth_batch_mixed_indices_reject_precedes_membership_ignore() {
        // Arrange: the second entry's ValidatorIndex(999) is NOT in the committee's
        // validator_indices, so the membership loop would yield the Ignore-class
        // ValidatorIndexMismatch if it ran first.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let signed = create_signed_role8_packet(
            PartialSignatureKind::RequestAuth,
            DEDUP_SIGNER,
            &fixture.private_key,
            fixture.proposal_slot,
            &[
                (dedup_root(0xD3), ValidatorIndex(0)),
                (dedup_root(0xD4), ValidatorIndex(999)),
            ],
        );

        // Act
        let result = fixture.deliver_packet(&mut duty_state, signed);

        // Assert: the packet-internal Reject wins over the local-metadata Ignore.
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::InconsistentValidatorIndices),
            "InconsistentValidatorIndices, not ValidatorIndexMismatch (structural check runs \
             before membership)",
        );
    }

    #[test]
    fn test_request_auth_batch_mixed_indices_rejected_without_local_metadata() {
        // Arrange: a committee view with EMPTY validator_indices (no local metadata yet), so
        // the membership loop is skipped entirely.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let mut no_metadata = fixture.committee_info.clone();
        no_metadata.validator_indices = vec![];

        let mixed = create_signed_role8_packet(
            PartialSignatureKind::RequestAuth,
            DEDUP_SIGNER,
            &fixture.private_key,
            fixture.proposal_slot,
            &[
                (dedup_root(0xD5), ValidatorIndex(0)),
                (dedup_root(0xD6), ValidatorIndex(999)),
            ],
        );

        // Act 1
        let mixed_result =
            fixture.deliver_packet_with_committee(&mut duty_state, mixed, &no_metadata);

        // Assert 1: the structural check does not depend on the local validator view.
        assert_validation_error(
            mixed_result,
            |failure| matches!(failure, ValidationFailure::InconsistentValidatorIndices),
            "InconsistentValidatorIndices (mixed indices with empty local validator_indices)",
        );

        // Act 2 + Assert 2: a uniform-index two-entry packet under the same empty view is
        // accepted; only the internal inconsistency is rejected, membership stays skipped.
        let uniform = fixture.batch_packet(
            PartialSignatureKind::RequestAuth,
            &[dedup_root(0xD7), dedup_root(0xD8)],
        );
        let uniform_result =
            fixture.deliver_packet_with_committee(&mut duty_state, uniform, &no_metadata);
        assert!(
            uniform_result.is_ok(),
            "Expected a uniform-index two-entry packet to be accepted with empty \
             validator_indices, got: {uniform_result:?}"
        );
    }

    // ---- Set-based budget ----

    #[test]
    fn test_request_auth_all_known_roots_packet_ignored() {
        // Arrange: roots A and B recorded by one accepted batch.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let (root_a, root_b) = (dedup_root(0xE1), dedup_root(0xE2));
        let first = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &[root_a, root_b],
        );
        assert!(
            first.is_ok(),
            "Expected batch [A, B] to be accepted, got: {first:?}"
        );

        // Act + Assert: the same set again, in either order, adds no new root.
        for (label, roots) in [("[A, B]", [root_a, root_b]), ("[B, A]", [root_b, root_a])] {
            let repeat =
                fixture.deliver_batch(&mut duty_state, PartialSignatureKind::RequestAuth, &roots);
            assert_validation_error(
                repeat,
                |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
                &format!("RelayedDuplicateMessage (batch {label} of already recorded roots)"),
            );
        }
    }

    #[test]
    fn test_request_auth_mixed_known_and_new_roots_accepted_and_records_only_new() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange: root A recorded singly.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let (root_a, root_b) = (dedup_root(0xE3), dedup_root(0xE4));
        let single_a = fixture.deliver(&mut duty_state, PartialSignatureKind::RequestAuth, root_a);
        assert!(
            single_a.is_ok(),
            "Expected root A to be accepted, got: {single_a:?}"
        );

        // Act: a batch mixing the known root A with the new root B.
        let mixed = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &[root_a, root_b],
        );

        // Assert: accepted (one new root), and B is now recorded.
        assert!(
            mixed.is_ok(),
            "Expected batch [A, B] with B new to be accepted, got: {mixed:?}"
        );
        let single_b = fixture.deliver(&mut duty_state, PartialSignatureKind::RequestAuth, root_b);
        assert_validation_error(
            single_b,
            |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
            "RelayedDuplicateMessage (B recorded by the mixed batch)",
        );

        // The two deliveries consumed exactly two budget slots: CAP - 2 further distinct roots
        // accept, the next one is over cap.
        for tag in 0..(CAP - 2) as u8 {
            let fresh = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::RequestAuth,
                dedup_root(tag),
            );
            assert!(
                fresh.is_ok(),
                "Expected fresh root #{tag} (budget consumed exactly 2 so far) to be accepted, \
                 got: {fresh:?}"
            );
        }
        let over = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            dedup_root((CAP - 2) as u8),
        );
        assert_too_many_roots(
            over,
            "TooManyDistinctSigningRoots (A and B consumed exactly two slots)",
        );
    }

    #[test]
    fn test_request_auth_repeated_roots_inside_packet_count_once() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let root_a = dedup_root(0xE5);

        // Act: one packet repeating root A three times.
        let repeated = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &[root_a, root_a, root_a],
        );

        // Assert: accepted, and it consumed ONE budget slot: CAP - 1 further distinct roots
        // accept, the next one is over cap.
        assert!(
            repeated.is_ok(),
            "Expected packet [A, A, A] to be accepted, got: {repeated:?}"
        );
        for tag in 0..(CAP - 1) as u8 {
            let fresh = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::RequestAuth,
                dedup_root(tag),
            );
            assert!(
                fresh.is_ok(),
                "Expected fresh root #{tag} ([A, A, A] consumed one slot) to be accepted, \
                 got: {fresh:?}"
            );
        }
        let over = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            dedup_root((CAP - 1) as u8),
        );
        assert_too_many_roots(
            over,
            "TooManyDistinctSigningRoots (repeated in-packet root counted once)",
        );
    }

    #[test]
    fn test_request_auth_budget_boundary_exact_fit_accepted() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange: CAP - 2 roots recorded singly, leaving exactly two slots.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        for tag in 0..(CAP - 2) as u8 {
            let single = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::RequestAuth,
                dedup_root(tag),
            );
            assert!(
                single.is_ok(),
                "Expected root #{tag} to be accepted, got: {single:?}"
            );
        }

        // Act: a batch of exactly two new roots.
        let exact_fit = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &[dedup_root(0xE6), dedup_root(0xE7)],
        );

        // Assert: |R| + |N| == cap is admitted; the budget is then full.
        assert!(
            exact_fit.is_ok(),
            "Expected a two-root batch filling the budget exactly to be accepted, \
             got: {exact_fit:?}"
        );
        let over = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            dedup_root(0xE8),
        );
        assert_too_many_roots(
            over,
            "TooManyDistinctSigningRoots (budget full after the exact-fit batch)",
        );
    }

    #[test]
    fn test_request_auth_over_budget_batch_records_nothing() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange: CAP - 2 roots recorded singly, leaving two slots; a batch of three new roots
        // X, Y, Z therefore overflows by one.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        for tag in 0..(CAP - 2) as u8 {
            let single = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::RequestAuth,
                dedup_root(tag),
            );
            assert!(
                single.is_ok(),
                "Expected root #{tag} to be accepted, got: {single:?}"
            );
        }
        let (root_x, root_y, root_z) = (dedup_root(0xF1), dedup_root(0xF2), dedup_root(0xF3));
        let over_batch = [root_x, root_y, root_z];

        // Act: the over-budget batch, twice.
        let first = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &over_batch,
        );
        let again = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &over_batch,
        );

        // Assert: both are over cap, and the second is NOT RelayedDuplicateMessage, which would
        // prove the first had recorded something.
        assert_too_many_roots(
            first,
            "TooManyDistinctSigningRoots (three new roots into two free slots)",
        );
        assert_too_many_roots(
            again,
            "TooManyDistinctSigningRoots, not RelayedDuplicateMessage (over-budget batch \
             recorded nothing)",
        );

        // X and Y singly are fresh accepts into the two free slots; Z then finds the budget
        // full.
        let single_x = fixture.deliver(&mut duty_state, PartialSignatureKind::RequestAuth, root_x);
        assert!(
            single_x.is_ok(),
            "Expected X singly to be accepted (never recorded), got: {single_x:?}"
        );
        let single_y = fixture.deliver(&mut duty_state, PartialSignatureKind::RequestAuth, root_y);
        assert!(
            single_y.is_ok(),
            "Expected Y singly to be accepted (never recorded), got: {single_y:?}"
        );
        let single_z = fixture.deliver(&mut duty_state, PartialSignatureKind::RequestAuth, root_z);
        assert_too_many_roots(
            single_z,
            "TooManyDistinctSigningRoots (Z finds the budget full after X and Y)",
        );
    }

    #[test]
    fn test_request_auth_forged_signature_batch_records_nothing() {
        // Arrange: a three-root batch signed with an unrelated key, so RSA verification fails
        // AFTER semantics and duty logic but BEFORE the budget update.
        let fixture = Role8Fixture::new();
        let (wrong_key, _wrong_public) = generate_test_key_pair();
        let mut duty_state = DutyState::new(64);
        let roots = dedup_roots(0xF4..0xF7);
        let entries: Vec<_> = roots
            .iter()
            .map(|root| (*root, ValidatorIndex(0)))
            .collect();
        let forged = create_signed_role8_packet(
            PartialSignatureKind::RequestAuth,
            DEDUP_SIGNER,
            &wrong_key,
            fixture.proposal_slot,
            &entries,
        );

        // Act
        let forged_result = fixture.deliver_packet(&mut duty_state, forged);

        // Assert: rejected at the signature check, and the honest batch of the same roots is a
        // fresh accept, not RelayedDuplicateMessage.
        assert_validation_error(
            forged_result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::SignatureVerificationFailed { .. }
                )
            },
            "SignatureVerificationFailed (forged three-root batch)",
        );
        let honest =
            fixture.deliver_batch(&mut duty_state, PartialSignatureKind::RequestAuth, &roots);
        assert!(
            honest.is_ok(),
            "Expected the honest batch after the forged one to be accepted (nothing recorded), \
             got: {honest:?}"
        );
    }

    // ---- Interaction with the kind-8 budget and the duty slot ----

    #[test]
    fn test_request_auth_full_batch_leaves_preferences_budget_untouched() {
        use crate::duty_state::{
            MAX_PROPOSER_PREFERENCES_DISTINCT_ROOTS as PREF_CAP,
            MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP,
        };

        // Arrange: one batch spends the whole RequestAuth budget.
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);
        let full = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &dedup_roots(0..CAP as u8),
        );
        assert!(
            full.is_ok(),
            "Expected the CAP-root batch to be accepted, got: {full:?}"
        );

        // Act + Assert: kind 8 still accepts distinct roots up to ITS OWN cap, then is over
        // cap on its own budget.
        for i in 0..PREF_CAP {
            let pref = fixture.deliver(
                &mut duty_state,
                PartialSignatureKind::ProposerPreferences,
                dedup_root(0x80 + i as u8),
            );
            assert!(
                pref.is_ok(),
                "Expected kind-8 root #{i} to be accepted after a full RequestAuth batch, \
                 got: {pref:?}"
            );
        }
        let pref_over = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            dedup_root(0x80 + PREF_CAP as u8),
        );
        assert_too_many_roots(
            pref_over,
            "TooManyDistinctSigningRoots (kind-8 cap hit on its own budget)",
        );
    }

    #[test]
    fn test_request_auth_batch_and_preferences_share_one_duty_slot() {
        use crate::duty_state::MAX_REQUEST_AUTH_DISTINCT_ROOTS as CAP;

        // Arrange
        let fixture = Role8Fixture::new();
        let mut duty_state = DutyState::new(64);

        // Act: a full RequestAuth batch and a kind-8 singleton at the same proposal_slot.
        let batch = fixture.deliver_batch(
            &mut duty_state,
            PartialSignatureKind::RequestAuth,
            &dedup_roots(0..CAP as u8),
        );
        let pref = fixture.deliver(
            &mut duty_state,
            PartialSignatureKind::ProposerPreferences,
            dedup_root(0x80),
        );

        // Assert: both accepted, and together they occupy ONE duty slot for the signer's epoch.
        assert!(
            batch.is_ok(),
            "Expected the CAP-root batch to be accepted, got: {batch:?}"
        );
        assert!(
            pref.is_ok(),
            "Expected the kind-8 singleton to be accepted, got: {pref:?}"
        );
        let epoch = fixture.proposal_slot.epoch(SLOTS_PER_EPOCH_TEST);
        assert_eq!(
            duty_state
                .get_or_create_operator(&DEDUP_SIGNER)
                .get_duty_count(epoch, SLOTS_PER_EPOCH_TEST),
            1,
            "Expected a CAP-entry RequestAuth batch plus a kind-8 packet to count as one duty \
             slot"
        );
    }

    #[test]
    fn test_request_auth_batch_rejected_before_gloas() {
        // Arrange: a two-entry RequestAuth batch under a spec whose Gloas fork activates at
        // GLOAS_ACTIVATION_EPOCH; the fixture's proposal_slot (epoch 0) is pre-Gloas.
        let fixture = Role8Fixture::new();
        let signed = fixture.batch_packet(
            PartialSignatureKind::RequestAuth,
            &[dedup_root(0xF8), dedup_root(0xF9)],
        );
        let mut context = create_proposer_preferences_context(
            &signed,
            &fixture.committee_info,
            &fixture.map,
            fixture.proposal_slot,
        );
        context.spec = spec_with_gloas(Some(GLOAS_ACTIVATION_EPOCH));

        // Act
        let result = validate_partial_signature_message(
            context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert: the fork gate runs before any batch handling.
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::RoleNotActiveBeforeEthFork {
                        minimum_fork: types::ForkName::Gloas,
                        ..
                    }
                )
            },
            "RoleNotActiveBeforeEthFork (two-entry RequestAuth batch pre-Gloas)",
        );
    }

    #[test]
    fn test_proposer_preferences_earlier_proposal_slot_after_later_accepted() {
        // Slot-advance exemption: ProposerPreferences is NOT a `monotonic_slot_role()`, because
        // a signer holds its whole lookahead of proposal slots at once. After a role-8 message
        // for a LATER `proposal_slot`, a role-8 message for an EARLIER `proposal_slot` (still
        // inside the lateness window) must be ACCEPTED — the stale-slot rejection does not apply.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signer_id = OperatorId(1);
        let later_slot = Slot::new(3);
        let earlier_slot = Slot::new(2);
        let mut duty_state = DutyState::new(64);

        // Genesis-slot-0 clock so `slot_start(earlier_slot)` is representable; `received_at` at
        // the later slot's start keeps both messages within earliness/lateness.
        let genesis = SystemTime::now();
        let received_at = proposer_preferences_slot_start(genesis, later_slot.as_u64());

        // First: process the LATER proposal_slot (advances the operator's max_slot).
        let signed_later = create_signed_proposer_preferences_message(
            signer_id,
            &private_key,
            later_slot,
            Hash256::from([0x11; 32]),
        );
        let context_later = create_proposer_preferences_context_at(
            &signed_later,
            &committee_info,
            &map,
            genesis,
            received_at,
        );
        let result_later = validate_partial_signature_message(
            context_later,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );
        assert!(
            result_later.is_ok(),
            "Expected later proposal_slot message to be accepted, got: {result_later:?}"
        );

        // Then: an EARLIER proposal_slot must still be accepted (no `SlotAlreadyAdvanced`).
        let signed_earlier = create_signed_proposer_preferences_message(
            signer_id,
            &private_key,
            earlier_slot,
            Hash256::from([0x22; 32]),
        );
        let context_earlier = create_proposer_preferences_context_at(
            &signed_earlier,
            &committee_info,
            &map,
            genesis,
            received_at,
        );
        let result_earlier = validate_partial_signature_message(
            context_earlier,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert
        assert!(
            result_earlier.is_ok(),
            "Expected earlier proposal_slot after a later one to be accepted (role-8 is not \
             monotonic), got: {result_earlier:?}"
        );
    }

    #[test]
    fn test_monotonic_role_earlier_slot_after_later_rejected() {
        // Contrast to the ProposerPreferences exemption above: a monotonic-slot role
        // (Aggregator) that has advanced to a later slot must REJECT an earlier slot with
        // `SlotAlreadyAdvanced`. The slot-advance check runs before timing, so a lenient
        // pre-Boole fork and long TTL keep the earlier message reaching that check.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signer_id = OperatorId(1);
        let mut duty_state = DutyState::new(64);

        // Pre-advance the operator's max_slot to slot 5 with a dummy Aggregator message.
        let dummy = PartialSignatureMessages {
            kind: PartialSignatureKind::SelectionProofPartialSig,
            slot: Slot::new(5),
            messages: VariableList::new(vec![PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: signer_id,
                validator_index: ValidatorIndex(0),
            }])
            .unwrap(),
        };
        duty_state
            .update_for_partial_signature(&dummy, &signer_id, Some(test_peer()))
            .unwrap();

        // Now an Aggregator message for an EARLIER slot (2) must be rejected.
        let (mut earlier_msgs, _) = create_test_partial_signature(
            Role::Aggregator,
            PartialSignatureKind::SelectionProofPartialSig,
            signer_id,
            PartialSigTestOptions::default(),
            Some(private_key.clone()),
        );
        earlier_msgs.slot = Slot::new(2);
        let msg_id = create_message_id_for_test(Role::Aggregator);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            earlier_msgs.as_ssz_bytes(),
        )
        .unwrap();
        let p_key = PKey::from_rsa(private_key).unwrap();
        let mut s = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        s.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = s.sign_to_vec().unwrap().try_into().unwrap();
        let signed_msg =
            SignedSSVMessage::new(vec![signature], vec![signer_id], ssv_msg, vec![]).unwrap();

        let now = SystemTime::now();
        let slot_clock = ManualSlotClock::new(
            Slot::new(2),
            now.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(12),
        );
        let validation_context = ValidationContext {
            signed_ssv_message: &signed_msg,
            committee_info: &committee_info,
            role: Role::Aggregator,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: SLOTS_PER_EPOCH_TEST,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys: &map,
            // Pre-Boole: Aggregator is still an active role.
            fork_schedule: generate_fork_schedule(Fork::Alan),
            spec: spec_with_gloas(None),
        };

        let result = validate_partial_signature_message(
            validation_context,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::SlotAlreadyAdvanced { .. }),
            "SlotAlreadyAdvanced (monotonic role rejects an earlier slot)",
        );
    }

    // ==================== ProposerPreferences proposer-assignment arm ====================
    //
    // `validate_beacon_duty` gained a `Role::ProposerPreferences` arm keyed on the envelope
    // `proposal_slot`. It rejects with `NoDuty` (Ignore) only when the slot's epoch is known
    // AND the validator is NOT the assigned proposer; an unknown epoch is tolerated (accepted),
    // and no RANDAO tolerance applies. These three cases drive the mock's
    // `is_epoch_known_for_proposers` / `is_validator_proposer_at_slot`.

    /// Runs the full ProposerPreferences pipeline with a mock configured for the given
    /// proposer-assignment knobs, returning the validation result.
    fn run_proposer_preferences_with_duties(
        epoch_known_for_proposers: bool,
        validator_is_proposer: bool,
    ) -> Result<ValidatedSSVMessage, ValidationFailure> {
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_proposer_preferences_message(
            OperatorId(1),
            &private_key,
            Slot::new(1),
            Hash256::from([0x33; 32]),
        );
        let validation_context =
            create_proposer_preferences_context(&signed_msg, &committee_info, &map, Slot::new(1));

        validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                // Map the two legacy knobs onto the pubkey-keyed lookup the arm now uses:
                // an unfetched epoch is `None` (tolerated), a fetched epoch reports
                // `Some(is the validator the assigned proposer)`.
                proposer_assignment: proposer_assignment_from_knobs(
                    epoch_known_for_proposers,
                    validator_is_proposer,
                ),
                ..Default::default()
            }),
        )
    }

    /// Maps the legacy `is_epoch_known_for_proposers` / `is_validator_proposer_at_slot`
    /// knobs onto the `proposer_assignment_at_slot` return the arm now consumes:
    /// unknown epoch -> `Unknown` (tolerated), known epoch -> `Assigned` / `NotAssigned`.
    fn proposer_assignment_from_knobs(epoch_known: bool, is_proposer: bool) -> DutyAssignment {
        match (epoch_known, is_proposer) {
            (false, _) => DutyAssignment::Unknown,
            (true, true) => DutyAssignment::Assigned,
            (true, false) => DutyAssignment::NotAssigned,
        }
    }

    #[test]
    fn test_proposer_preferences_assigned_proposer_accepted() {
        // Known epoch + validator IS the assigned proposer → accepted.
        let result = run_proposer_preferences_with_duties(true, true);
        assert!(
            result.is_ok(),
            "Expected assigned proposer to be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_proposer_preferences_known_epoch_not_assigned_no_duty() {
        // Known epoch + validator is NOT the assigned proposer → `NoDuty` (maps to Ignore).
        let result = run_proposer_preferences_with_duties(true, false);
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::NoDuty),
            "NoDuty (known epoch, validator not the assigned proposer)",
        );
        // Pin the Ignore mapping so a future reclassification of NoDuty is caught here.
        // `MessageAcceptance` does not implement `PartialEq`, so match on the variant.
        assert!(
            matches!(
                MessageAcceptance::from(&ValidationFailure::NoDuty),
                MessageAcceptance::Ignore
            ),
            "NoDuty must map to Ignore"
        );
    }

    #[test]
    fn test_proposer_preferences_unknown_epoch_tolerated() {
        // Unknown epoch → the assignment check is skipped and the message is accepted
        // (tolerated while proposer duties for that epoch are not yet fetched). The
        // not-assigned flag is irrelevant here because the `&&` short-circuits on the
        // unknown epoch.
        let result = run_proposer_preferences_with_duties(false, false);
        assert!(
            result.is_ok(),
            "Expected unknown-epoch ProposerPreferences to be tolerated (accepted), got: {result:?}"
        );
    }

    /// Runs the full ProposerPreferences pipeline, driving `proposer_assignment_at_slot`
    /// DIRECTLY with `proposer_assignment` (rather than via the legacy knob mapping) and
    /// allowing the caller to supply the `committee_info`. This pins the pubkey-keyed arm
    /// introduced in #1142, which no longer consults `committee_info.validator_indices`.
    fn run_proposer_preferences_with_assignment(
        committee_info: crate::CommitteeInfo,
        proposer_assignment: DutyAssignment,
    ) -> Result<ValidatedSSVMessage, ValidationFailure> {
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_proposer_preferences_message(
            OperatorId(1),
            &private_key,
            Slot::new(1),
            Hash256::from([0x33; 32]),
        );
        let validation_context =
            create_proposer_preferences_context(&signed_msg, &committee_info, &map, Slot::new(1));

        validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                proposer_assignment,
                ..Default::default()
            }),
        )
    }

    #[test]
    fn test_proposer_preferences_assigned_pubkey_accepted_with_unresolved_local_index() {
        // #1142: the `ProposerPreferences` arm is keyed on the message-id validator PUBKEY via
        // `proposer_assignment_at_slot`, and no longer reads `committee_info.validator_indices`.
        // A locally-unresolved validator index (empty `validator_indices`) must therefore NOT
        // block an otherwise-assigned proposer. Before #1142 the index-based path would have
        // failed to find a validator index and rejected the message.

        // Arrange: committee with members but NO resolved local validator indices, and a mock
        // reporting the pubkey IS the assigned proposer at the slot (`Assigned`).
        let committee_info = crate::CommitteeInfo {
            committee_members: create_committee_info(FOUR_NODE_COMMITTEE).committee_members,
            validator_indices: vec![],
        };

        // Act
        let result =
            run_proposer_preferences_with_assignment(committee_info, DutyAssignment::Assigned);

        // Assert: accepted purely on the pubkey-keyed assignment, index resolution irrelevant.
        assert!(
            result.is_ok(),
            "Expected assigned pubkey to be accepted despite an unresolved local validator \
             index, got: {result:?}"
        );
    }

    #[test]
    fn test_proposer_preferences_assignment_some_true_accepted() {
        // #1142: `proposer_assignment_at_slot` == `Assigned` (assigned proposer) -> accepted.
        // Arrange
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        // Act
        let result =
            run_proposer_preferences_with_assignment(committee_info, DutyAssignment::Assigned);
        // Assert
        assert!(
            result.is_ok(),
            "Expected `Assigned` assignment to be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_proposer_preferences_assignment_some_false_no_duty_maps_to_ignore() {
        // #1142: `proposer_assignment_at_slot` == `NotAssigned` (fetched epoch proves the pubkey
        // is NOT the proposer at this slot) -> `NoDuty`, which must map to `Ignore`.
        // Arrange
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        // Act
        let result =
            run_proposer_preferences_with_assignment(committee_info, DutyAssignment::NotAssigned);
        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::NoDuty),
            "NoDuty (NotAssigned: fetched epoch, pubkey not the assigned proposer)",
        );
        assert!(
            matches!(
                MessageAcceptance::from(&ValidationFailure::NoDuty),
                MessageAcceptance::Ignore
            ),
            "NoDuty must map to Ignore"
        );
    }

    #[test]
    fn test_proposer_preferences_assignment_none_tolerated() {
        // #1142: `proposer_assignment_at_slot` == `Unknown` (slot's epoch not fetched / unknown) ->
        // tolerated (accepted). Only `NotAssigned` rejects.
        // Arrange
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        // Act
        let result =
            run_proposer_preferences_with_assignment(committee_info, DutyAssignment::Unknown);
        // Assert
        assert!(
            result.is_ok(),
            "Expected `Unknown` (unfetched epoch) assignment to be tolerated (accepted), got: \
             {result:?}"
        );
    }

    #[test]
    fn test_local_proposer_positive_preferences_and_request_auth_keep_rsa_validation() {
        // Arrange: the receive-side view is negative for both kinds sharing the preferences role.
        let (committee, private_key, keys) = four_node_committee_and_keypair();
        let (wrong_key, _) = generate_test_key_pair();
        let signer = OperatorId(1);
        let slot = Slot::new(0);
        for kind in [
            PartialSignatureKind::ProposerPreferences,
            PartialSignatureKind::RequestAuth,
        ] {
            for (local_positive, valid_signature) in [(false, true), (true, true), (true, false)] {
                let (_, message) = create_test_partial_signature(
                    Role::ProposerPreferences,
                    kind,
                    signer,
                    PartialSigTestOptions::default(),
                    Some(if valid_signature {
                        private_key.clone()
                    } else {
                        wrong_key.clone()
                    }),
                );
                let context =
                    create_proposer_preferences_context(&message, &committee, &keys, slot);

                // Act: exercise the full partial-signature pipeline, including RSA after duties.
                let result = validate_partial_signature_message(
                    context,
                    &mut DutyState::new(2 * SLOTS_PER_EPOCH_TEST as usize),
                    Arc::new(MockDutiesProvider {
                        proposer_assignment: DutyAssignment::NotAssigned,
                        local_proposer_assignment: local_positive,
                        ..Default::default()
                    }),
                );

                // Assert: positive evidence bypasses only the negative assignment check.
                match (local_positive, valid_signature) {
                    (false, _) => assert!(matches!(result, Err(ValidationFailure::NoDuty))),
                    (true, true) => assert!(result.is_ok(), "{kind:?}: {result:?}"),
                    (true, false) => assert!(matches!(
                        result,
                        Err(ValidationFailure::SignatureVerificationFailed { .. })
                    )),
                }
            }
        }
    }

    #[test]
    fn test_proposer_role_still_uses_index_path_not_pubkey_assignment() {
        // Regression pin for #1142: the INDEX-based `Role::Proposer` arm of `validate_beacon_duty`
        // is unchanged. It must decide purely on `is_validator_proposer_at_slot` (the index-keyed
        // lookup), independent of the new pubkey-keyed `proposer_assignment_at_slot`. We prove the
        // separation by driving the two lookups to OPPOSITE verdicts:
        //   - `proposer_assignment = DutyAssignment::Assigned` (the pubkey arm would ACCEPT), yet
        //   - `validator_is_proposer = false`  (the index arm must REJECT with `NoDuty`).
        // The Proposer path must reject, showing it never consulted the pubkey assignment.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (_, signed_msg) = create_test_partial_signature(
            Role::Proposer,
            PartialSignatureKind::PostConsensus,
            OperatorId(1),
            PartialSigTestOptions::default(),
            None,
        );
        let binding = generate_random_rsa_public_keys(signed_msg.operator_ids().len());
        let map = create_operator_pub_keys(committee_info.committee_members.clone(), binding);
        let validation_context = create_test_validation_context(
            &signed_msg,
            &committee_info,
            Role::Proposer,
            &map,
            generate_fork_schedule(Fork::Alan),
        );

        // Act: `randao_msg = false` so the Proposer arm goes straight to the index check.
        let result = validate_beacon_duty(
            &validation_context,
            Slot::new(0),
            false,
            Arc::new(MockDutiesProvider {
                validator_is_proposer: false,
                proposer_assignment: DutyAssignment::Assigned,
                ..Default::default()
            }),
        );

        // Assert: rejected by the index arm; the pubkey `Assigned` did not rescue it.
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::NoDuty),
            "NoDuty (Role::Proposer index path unchanged, ignores pubkey assignment)",
        );
    }

    #[test]
    fn test_proposer_preferences_ring_avoids_lookahead_collision() {
        // SIP-94 §7: an accepted future proposal must not evict a still-live earlier
        // proposal's dedup state. At receipt slot 32, proposal slots 30 and 94 are valid
        // and remain 64 slots apart, exercising the original short-ring collision.
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signer_id = OperatorId(1);

        // Exercise the production ring-size selector so this test fails if the role-8 arm ever
        // loses its lookahead-sized ring. `spec_with_gloas(None)` is mainnet-based
        // (`min_seed_lookahead` = 1), so the selected ring is (1 + 1) * spe + 2 * spe = 128.
        let spec = spec_with_gloas(None);
        let ring = crate::stored_slot_count(Role::ProposerPreferences, SLOTS_PER_EPOCH_TEST, &spec);
        let mut duty_state = DutyState::new(ring);

        // Guard: a representative non-role-8 role keeps the count-exact default (two epochs plus
        // the late-slot allowance plus a margin slot), confirming the lookahead expansion is
        // specific to `ProposerPreferences`.
        assert_eq!(
            crate::stored_slot_count(Role::Proposer, SLOTS_PER_EPOCH_TEST, &spec),
            (2 * SLOTS_PER_EPOCH_TEST + crate::LATE_SLOT_ALLOWANCE + 1) as usize,
        );

        let wall_slot = Slot::new(SLOTS_PER_EPOCH_TEST);
        let slot_s = wall_slot - Slot::new(crate::LATE_SLOT_ALLOWANCE);
        let far_slot = slot_s + Slot::new(2 * SLOTS_PER_EPOCH_TEST);
        // Note: slot_s and far_slot differ by exactly 2*spe = 64. The ring length is 128, so
        // they map to DISTINCT indices only because the ring covers the whole lookahead; a
        // 2*spe-sized ring (64) would alias them and this test would fail.

        // 1) Accept a first root at slot S.
        let signed_s1 = create_signed_proposer_preferences_message(
            signer_id,
            &private_key,
            slot_s,
            Hash256::from([0xA1; 32]),
        );
        let ctx_s1 =
            create_proposer_preferences_context(&signed_s1, &committee_info, &map, wall_slot);
        // Deliver the first `0xA1` root; its exact-duplicate resend below must classify as an
        // Ignore-class `RelayedDuplicateMessage` (recorded-root repeat, peer-agnostic).
        assert!(
            validate_partial_signature_message(
                ctx_s1,
                &mut duty_state,
                Arc::new(MockDutiesProvider::default()),
            )
            .is_ok(),
            "Expected first root at slot S to be accepted"
        );

        // 2) Accept a root at the far slot S + 2*spe (still within the earliness allowance).
        let signed_far = create_signed_proposer_preferences_message(
            signer_id,
            &private_key,
            far_slot,
            Hash256::from([0xB1; 32]),
        );
        // Receipt stays at epoch 1 start, the earliest arrival for the epoch-2 proposal.
        let ctx_far =
            create_proposer_preferences_context(&signed_far, &committee_info, &map, wall_slot);
        assert!(
            validate_partial_signature_message(
                ctx_far,
                &mut duty_state,
                Arc::new(MockDutiesProvider::default()),
            )
            .is_ok(),
            "Expected root at far slot S + 2*spe to be accepted"
        );

        // 3) A NEW distinct root at slot S must still be accepted: slot S's role-8 root set
        //    survived the far-slot write (no ring-index collision reset it).
        let signed_s2 = create_signed_proposer_preferences_message(
            signer_id,
            &private_key,
            slot_s,
            Hash256::from([0xA2; 32]),
        );
        let ctx_s2 =
            create_proposer_preferences_context(&signed_s2, &committee_info, &map, wall_slot);
        let result_s2 = validate_partial_signature_message(
            ctx_s2,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );

        // Assert: accepted as a genuinely new distinct root (state preserved), not treated as
        // slot S's first message (which a collision-reset would have produced).
        assert!(
            result_s2.is_ok(),
            "Expected a new distinct root at slot S to be accepted (ring preserved S's dedup \
             state across the far-slot write), got: {result_s2:?}"
        );

        // Cross-check that slot S really did accumulate two distinct roots (dedup state alive):
        // an EXACT-duplicate of the first root at S is now an Ignore-class duplicate.
        let signed_dup = create_signed_proposer_preferences_message(
            signer_id,
            &private_key,
            slot_s,
            Hash256::from([0xA1; 32]), // same as signed_s1
        );
        let ctx_dup =
            create_proposer_preferences_context(&signed_dup, &committee_info, &map, wall_slot);
        let result_dup = validate_partial_signature_message(
            ctx_dup,
            &mut duty_state,
            Arc::new(MockDutiesProvider::default()),
        );
        assert_validation_error(
            result_dup,
            |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
            "RelayedDuplicateMessage (slot S retained its first root across the far-slot write)",
        );
    }

    #[test]
    fn test_proposer_preferences_saturated_epochs_not_conflated() {
        // SIP-94 §7: duty counts remain separate across proposal epochs. At receipt
        // slot 32, slots 30 and 31 remain live while epoch-2 proposals are eligible.
        // The epoch-0 duties must not inflate epoch 1's count after epoch 2 is seen.
        let (committee_info, private_key, map) = four_node_committee_and_keypair();
        let signer_id = OperatorId(1);

        // Production ring-size selector: (1 + 1) * spe + 2 * spe = 128 on mainnet-based specs.
        let spec = spec_with_gloas(None);
        let ring = crate::stored_slot_count(Role::ProposerPreferences, SLOTS_PER_EPOCH_TEST, &spec);
        let mut duty_state = DutyState::new(ring);

        let wall_slot = Slot::new(32);
        let accept = |duty_state: &mut DutyState, slot: Slot| {
            // One distinct root per slot; the dedup set is per (signer, slot).
            let signed = create_signed_proposer_preferences_message(
                signer_id,
                &private_key,
                slot,
                Hash256::from([slot.as_u64() as u8; 32]),
            );
            let ctx =
                create_proposer_preferences_context(&signed, &committee_info, &map, wall_slot);
            let result = validate_partial_signature_message(
                ctx,
                duty_state,
                Arc::new(MockDutiesProvider::default()),
            );
            assert!(
                result.is_ok(),
                "expected acceptance at slot {slot}, got: {result:?}"
            );
        };

        // Arrange: fill 30 epoch-1 duties, then record a future epoch-2 duty.
        for slot in 32..62u64 {
            accept(&mut duty_state, Slot::new(slot));
        }
        accept(&mut duty_state, Slot::new(64));

        // Act: both still-live epoch-0 duties arrive after epoch 2 was recorded.
        // Historical two-bucket counters added these to epoch 1's previous bucket.
        accept(&mut duty_state, Slot::new(30));
        accept(&mut duty_state, Slot::new(31));

        // Assert: epoch 1 has only 30 occupied duties, so its next free slot is accepted.
        accept(&mut duty_state, Slot::new(62));
    }

    // The first mainnet-sized sync committee period ends at slot 8191.
    const EPOCHS_PER_SYNC_PERIOD: u64 = 256;
    const FIRST_NEW_PERIOD_SLOT: u64 = EPOCHS_PER_SYNC_PERIOD * SLOTS_PER_EPOCH_TEST;
    const LAST_OLD_PERIOD_SLOT: u64 = FIRST_NEW_PERIOD_SLOT - 1;
    const FINAL_PERIOD_EPOCH_START: u64 = FIRST_NEW_PERIOD_SLOT - SLOTS_PER_EPOCH_TEST;
    const OUTGOING_PERIOD: u64 = 0;
    const INCOMING_PERIOD: u64 = 1;

    fn sync_rollover_duties(periods: &[u64], validator: ValidatorIndex) -> Arc<MockDutiesProvider> {
        Arc::new(MockDutiesProvider {
            sync_committee_memberships: Some(
                periods.iter().map(|&period| (period, validator)).collect(),
            ),
            ..Default::default()
        })
    }

    fn sync_rollover_context<'a>(
        signed: &'a SignedSSVMessage,
        committee: &'a crate::CommitteeInfo,
        role: Role,
        keys: &'a HashMap<OperatorId, Rsa<Public>>,
        received_slot: u64,
    ) -> ValidationContext<'a, ManualSlotClock> {
        let fork = if role == Role::AggregatorCommittee {
            Fork::Boole
        } else {
            Fork::Alan
        };
        let mut context = create_test_validation_context(
            signed,
            committee,
            role,
            keys,
            generate_fork_schedule(fork),
        );
        context.slots_per_epoch = SLOTS_PER_EPOCH_TEST;
        context.epochs_per_sync_committee_period = EPOCHS_PER_SYNC_PERIOD;
        let slot_clock =
            ManualSlotClock::new(Slot::new(0), Duration::ZERO, Duration::from_secs(12));
        slot_clock.set_slot(received_slot);
        context.received_at = UNIX_EPOCH + slot_clock.now_duration().expect("test clock is set");
        context.slot_clock = slot_clock;
        context
    }

    #[test]
    fn test_sync_rollover_contribution_accepts_either_committee_only_at_boundary() {
        let (mut committee, private_key, keys) = four_node_committee_and_keypair();
        let validator = ValidatorIndex(0);
        committee.validator_indices = vec![validator];
        let role = Role::SyncCommittee;

        // The slot before rollover requires the outgoing committee. The first slot after
        // rollover requires the incoming committee. The final old slot accepts either, even
        // if the packet arrives after rollover with only the incoming period cached.
        let cases: &[(&[u64], [bool; 3])] = &[
            (&[OUTGOING_PERIOD], [true, true, false]),
            (&[INCOMING_PERIOD], [false, true, true]),
            (&[OUTGOING_PERIOD, INCOMING_PERIOD], [true, true, true]),
            (&[], [false, false, false]),
        ];
        let last_slot = LAST_OLD_PERIOD_SLOT;
        let next_slot = FIRST_NEW_PERIOD_SLOT;
        for &(periods, [before, last, after]) in cases {
            let duties = sync_rollover_duties(periods, validator);
            for (slot, received_slot, expected_acceptance) in [
                (last_slot - 1, last_slot - 1, before),
                (last_slot - 1, next_slot, before),
                (last_slot, last_slot, last),
                (last_slot, next_slot, last),
                (next_slot, next_slot, after),
            ] {
                let signed = create_signed_partial_sig_message_at(
                    role,
                    PartialSignatureKind::ContributionProofs,
                    FIRST_SIGNER,
                    &private_key,
                    Slot::new(slot),
                );
                let context =
                    sync_rollover_context(&signed, &committee, role, &keys, received_slot);
                let mut state = DutyState::new(crate::stored_slot_count(
                    role,
                    context.slots_per_epoch,
                    &context.spec,
                ));

                let result =
                    validate_partial_signature_message(context, &mut state, duties.clone());

                let matched_expectation = if expected_acceptance {
                    result.is_ok()
                } else {
                    matches!(result, Err(ValidationFailure::NoDuty))
                };
                assert!(
                    matched_expectation,
                    "periods {periods:?}, message slot {slot}, receipt slot {received_slot}: \
                     expected acceptance = {expected_acceptance}, got {result:?}"
                );
            }
        }
    }

    #[test]
    fn test_sync_rollover_committee_duty_limit_considers_both_periods_in_final_epoch() {
        let (committee, private_key, keys) = four_node_committee_and_keypair();
        // Only the second of the two local validators is assigned. One assignment raises the
        // normal 2*V limit of four to the full epoch for either role.
        let sync_cap = SLOTS_PER_EPOCH_TEST;
        let regular_cap = 2 * committee.validator_indices.len() as u64;
        let cases: &[(&[u64], [u64; 3])] = &[
            (&[OUTGOING_PERIOD], [sync_cap, sync_cap, regular_cap]),
            (&[INCOMING_PERIOD], [regular_cap, sync_cap, sync_cap]),
            (
                &[OUTGOING_PERIOD, INCOMING_PERIOD],
                [sync_cap, sync_cap, sync_cap],
            ),
            (&[], [regular_cap, regular_cap, regular_cap]),
        ];

        for role in [Role::Committee, Role::AggregatorCommittee] {
            let signed = create_signed_partial_sig_message_at(
                role,
                PartialSignatureKind::PostConsensus,
                FIRST_SIGNER,
                &private_key,
                Slot::new(LAST_OLD_PERIOD_SLOT),
            );
            let context =
                sync_rollover_context(&signed, &committee, role, &keys, FIRST_NEW_PERIOD_SLOT);

            for &(periods, [before, final_epoch, after]) in cases {
                let duties = sync_rollover_duties(periods, ValidatorIndex(123));
                let slot_cases = [(FINAL_PERIOD_EPOCH_START - 1, before)]
                    .into_iter()
                    .chain(
                        (FINAL_PERIOD_EPOCH_START..FIRST_NEW_PERIOD_SLOT)
                            .map(|slot| (slot, final_epoch)),
                    )
                    .chain([(FIRST_NEW_PERIOD_SLOT, after)]);
                for (slot, expected) in slot_cases {
                    let limit = crate::duty_limit(
                        &context,
                        Slot::new(slot),
                        &committee.validator_indices,
                        duties.clone(),
                    )
                    .expect("compute the committee duty limit");

                    assert_eq!(
                        limit,
                        Some(expected),
                        "role {role:?}, periods {periods:?}, message slot {slot}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_sync_rollover_committee_counts_out_of_order_first_seen_slots() {
        let (mut committee, private_key, keys) = four_node_committee_and_keypair();
        let validator = ValidatorIndex(0);
        committee.validator_indices = vec![validator];
        let duties = sync_rollover_duties(&[INCOMING_PERIOD], validator);
        let role = Role::Committee;
        let last_slot = LAST_OLD_PERIOD_SLOT;
        let spec = spec_with_gloas(None);
        let mut state = DutyState::new(crate::stored_slot_count(role, SLOTS_PER_EPOCH_TEST, &spec));

        // Receive all three after rollover. The third arrival is a first-seen slot below the
        // signer's highest slot, and the only local validator has only incoming membership.
        // An honest validator has at most two duty slots here, so the third only pins the limit.
        for slot in [last_slot - 2, last_slot, last_slot - 1] {
            let signed = create_signed_partial_sig_message_at(
                role,
                PartialSignatureKind::PostConsensus,
                FIRST_SIGNER,
                &private_key,
                Slot::new(slot),
            );
            let context =
                sync_rollover_context(&signed, &committee, role, &keys, FIRST_NEW_PERIOD_SLOT);

            let result = validate_partial_signature_message(context, &mut state, duties.clone());

            assert!(
                result.is_ok(),
                "expected first message at slot {slot} to pass, got {result:?}"
            );
        }

        let epoch = Slot::new(last_slot).epoch(SLOTS_PER_EPOCH_TEST);
        assert_eq!(
            state
                .get_or_create_operator(&FIRST_SIGNER)
                .get_duty_count(epoch, SLOTS_PER_EPOCH_TEST),
            3
        );
    }

    #[test]
    fn test_voluntary_exit_beyond_ttl_rejected() {
        // Setup
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);
        let signed_msg = create_signed_partial_sig_message(
            Role::VoluntaryExit,
            PartialSignatureKind::VoluntaryExit,
            OperatorId(1),
            &private_key,
        );

        let fork_schedule = ForkSchedule::new(Fork::Alan, DomainType::default(), "testing");
        let validation_context = create_ttl_validation_context(
            &signed_msg,
            &committee_info,
            Role::VoluntaryExit,
            &map,
            BEYOND_TTL_SLOTS,
            Arc::new(fork_schedule),
        );

        // Execute
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 1,
                ..Default::default()
            }),
        );

        // Assert
        assert_validation_error(
            result,
            |failure| matches!(failure, ValidationFailure::LateSlotMessage { .. }),
            "LateSlotMessage",
        );
    }

    #[test]
    fn test_aggregator_partial_sig_rejected_after_boole() {
        // Arrange
        let committee_info = create_committee_info(FOUR_NODE_COMMITTEE);
        let (private_key, public_key) = generate_test_key_pair();
        let map =
            create_operator_pub_keys(committee_info.committee_members.clone(), vec![public_key]);

        let (_, signed_msg) = create_test_partial_signature(
            Role::Aggregator,
            PartialSignatureKind::SelectionProofPartialSig,
            OperatorId(1),
            PartialSigTestOptions::default(),
            Some(private_key),
        );

        // Create validation context with Boole fork (Boole is active)
        let validation_context = create_test_validation_context_with_fork(
            &signed_msg,
            &committee_info,
            Role::Aggregator,
            &map,
            Some(generate_fork_schedule(Fork::Boole)),
        );

        // Act
        let result = validate_partial_signature_message(
            validation_context,
            &mut DutyState::new(64),
            Arc::new(MockDutiesProvider {
                voluntary_exit_duty_count: 0,
                ..Default::default()
            }),
        );

        // Assert - Should be rejected after Boole
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::RoleNotActiveAfterFork {
                        role: Role::Aggregator,
                        deprecated_since_fork: Fork::Boole,
                        ..
                    }
                )
            },
            "RoleNotActiveAfterFork for Aggregator",
        );
    }

    // ==================== Aggregator duty-limit helpers ====================

    /// Slot layout for the Aggregator duty-limit test: three distinct duty slots inside
    /// epoch 0, in ascending order because Aggregator is a monotonic-slot role.
    const AGGREGATOR_SLOT_A: u64 = 1;
    const AGGREGATOR_SLOT_B: u64 = 2;
    const AGGREGATOR_SLOT_C: u64 = 3;

    /// Helper to create a SignedSSVMessage for Aggregator testing at a chosen slot.
    fn create_signed_aggregator_message(
        signer_id: OperatorId,
        private_key: &Rsa<Private>,
        kind: PartialSignatureKind,
        slot: Slot,
    ) -> SignedSSVMessage {
        let partial_sig_messages = PartialSignatureMessages {
            kind,
            slot,
            messages: VariableList::new(vec![PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::from([0u8; 32]),
                signer: signer_id,
                // ValidatorIndex(0) is in the test committee's validator_indices.
                validator_index: ValidatorIndex(0),
            }])
            .unwrap(),
        };

        let msg_id = create_message_id_for_test(Role::Aggregator);
        let ssv_msg = SSVMessage::new(
            MsgType::SSVPartialSignatureMsgType,
            msg_id,
            partial_sig_messages.as_ssz_bytes(),
        )
        .unwrap();

        let p_key = PKey::from_rsa(private_key.clone()).unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), &p_key).unwrap();
        signer.update(&ssv_msg.as_ssz_bytes()).unwrap();
        let signature = signer.sign_to_vec().unwrap().try_into().unwrap();

        SignedSSVMessage::new(vec![signature], vec![signer_id], ssv_msg, vec![]).unwrap()
    }

    /// Builds an Aggregator validation context whose genesis (slot 0) sits
    /// `AGGREGATOR_SLOT_C` slots in the past, so every duty slot used by the test has
    /// started by `received_at` (Aggregator has no earliness allowance) and none is
    /// anywhere near the `slots_per_epoch + LATE_SLOT_ALLOWANCE` lateness bound.
    fn create_aggregator_context<'a>(
        signed_msg: &'a SignedSSVMessage,
        committee_info: &'a crate::CommitteeInfo,
        operator_pub_keys: &'a HashMap<OperatorId, Rsa<Public>>,
    ) -> ValidationContext<'a, ManualSlotClock> {
        let now = SystemTime::now();
        let genesis = now - Duration::from_secs(12 * AGGREGATOR_SLOT_C);
        let slot_clock = ManualSlotClock::new(
            Slot::new(0),
            genesis.duration_since(UNIX_EPOCH).unwrap(),
            Duration::from_secs(12),
        );

        ValidationContext {
            signed_ssv_message: signed_msg,
            committee_info,
            role: Role::Aggregator,
            received_from: test_peer(),
            received_at: now,
            slots_per_epoch: SLOTS_PER_EPOCH_TEST,
            epochs_per_sync_committee_period: 256,
            sync_committee_size: 512,
            slot_clock,
            operator_pub_keys,
            // Aggregator is deprecated at Boole; Alan keeps the role active.
            fork_schedule: generate_fork_schedule(Fork::Alan),
            spec: spec_with_gloas(None),
        }
    }

    #[test]
    fn test_aggregator_duty_limit_enforced_and_follow_ups_exempt() {
        // Aggregator's per-epoch duty limit is 2, and only the FIRST message of a duty
        // consumes it: follow-up messages for an already-counted slot are exempt, so the
        // last allowed duty can still complete its post-consensus phase. This drives
        // validate_partial_signature_message end to end and pins both halves: the
        // follow-up exemption at the limit (step 4) and the enforcement of the
        // ring-derived count against a fresh duty (step 5).
        let (committee_info, private_key, map) = four_node_committee_and_keypair();
        let signer_id = OperatorId(1);

        // Production ring-size selector: 2 * spe + LATE_SLOT_ALLOWANCE + 1 = 67 for
        // Aggregator, shared across all five calls so counts accumulate.
        let spec = spec_with_gloas(None);
        let ring = crate::stored_slot_count(Role::Aggregator, SLOTS_PER_EPOCH_TEST, &spec);
        let mut duty_state = DutyState::new(ring);

        let run = |duty_state: &mut DutyState, kind: PartialSignatureKind, slot: u64| {
            let signed =
                create_signed_aggregator_message(signer_id, &private_key, kind, Slot::new(slot));
            let ctx = create_aggregator_context(&signed, &committee_info, &map);
            validate_partial_signature_message(
                ctx,
                duty_state,
                Arc::new(MockDutiesProvider::default()),
            )
        };

        // 1) First duty at slot A: count 0 < 2, accepted.
        let result = run(
            &mut duty_state,
            PartialSignatureKind::SelectionProofPartialSig,
            AGGREGATOR_SLOT_A,
        );
        assert!(
            result.is_ok(),
            "first duty must be accepted, got: {result:?}"
        );

        // 2) Follow-up at slot A: same duty, exempt from the count.
        let result = run(
            &mut duty_state,
            PartialSignatureKind::PostConsensus,
            AGGREGATOR_SLOT_A,
        );
        assert!(
            result.is_ok(),
            "follow-up for the first duty must be accepted, got: {result:?}"
        );

        // 3) Second duty at slot B: count 1 < 2, accepted.
        let result = run(
            &mut duty_state,
            PartialSignatureKind::SelectionProofPartialSig,
            AGGREGATOR_SLOT_B,
        );
        assert!(
            result.is_ok(),
            "second duty must be accepted, got: {result:?}"
        );

        // 4) Follow-up at slot B: the derived count now equals the limit, but a follow-up
        //    contributes no new duty and must not be re-checked against it.
        let result = run(
            &mut duty_state,
            PartialSignatureKind::PostConsensus,
            AGGREGATOR_SLOT_B,
        );
        assert!(
            result.is_ok(),
            "follow-up for the last allowed duty must be exempt from the duty limit, got: \
             {result:?}"
        );

        // 5) Third duty at slot C: count 2 >= limit 2, rejected.
        let result = run(
            &mut duty_state,
            PartialSignatureKind::SelectionProofPartialSig,
            AGGREGATOR_SLOT_C,
        );
        assert_validation_error(
            result,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::ExcessiveDutyCount {
                        got: 2,
                        limit: 2,
                        role: Role::Aggregator,
                    }
                )
            },
            "ExcessiveDutyCount with got=2, limit=2 (third Aggregator duty in the epoch)",
        );
    }
}

#[cfg(test)]
#[path = "ptc_tests.rs"]
mod ptc_tests;
