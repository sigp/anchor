//! Integration tests for the ProposerPreferences path in `sign_proposer_preferences()`.
//!
//! These tests pin the two decisions that are unique to this duty and share no coverage with any
//! other signing path:
//!  - the signing domain is keyed by the *proposal* slot's epoch (`Domain::ProposerPreferences`),
//!  - the partial-signature collection is scheduled at the future `proposal_slot` itself (SIP-94
//!    §5/§7), not `slot_clock.now()` and not the proposal epoch's start slot. Peers accept the
//!    future slot via the ProposerPreferences role's earliness allowance and validate proposer
//!    assignment against it (#1062), and keying the collector to `proposal_slot` keeps it alive
//!    until `proposal_slot + 1` passes.
//!
//! Scope of the slot assertions: these tests assert `call.metadata.slot`, the value captured by
//! the mock at the `sign_and_collect` trait boundary. The real `create_message` that builds the
//! on-wire `PartialSignatureMessages` never runs here, so the wire-slot field is not observed
//! directly. `create_message` copies `metadata.slot` verbatim into `PartialSignatureMessages.slot`
//! (see `signature_collector::SignatureCollectorManager::create_message`), and that verbatim copy
//! is covered by signature_collector's own tests; asserting `metadata.slot` therefore pins the
//! input to that copy.
use std::{
    num::NonZeroU64,
    sync::{Arc, LazyLock},
    task::Poll,
    time::Duration,
};

use builder_types::{RequestAuth, RequestAuthData};
use database::{
    FeeRecipientChange, FeeRecipientCheckpoint, NetworkDatabase, test_utils::generators::pubkey,
};
use signature_collector::{CollectionError, SignatureRequester};
use slot_clock::SlotClock;
use ssv_types::{OperatorId, msgid::Role, partial_sig::PartialSignatureKind};
use types::{
    Address, ChainSpec, Domain, Epoch, EthSpec, GasLimitSchedule, GasLimitScheduleEntry, Hash256,
    MainnetEthSpec, ProposerPreferences, SignedRoot, Slot,
};
use validator_store::ValidatorStore;

use super::common::*;
use crate::{Error, GasLimitOverrides, SpecificError};

/// Non-zero so a correctly echoed beacon index is distinguishable from an accidental default 0.
const STARTING_VALIDATOR_INDEX: usize = 5;
/// Distinctive fee recipient / gas limit so an echoed message is distinguishable from a default.
const TEST_GAS_LIMIT: u64 = 30_000_000;
/// Number of epochs a lookahead proposal slot sits ahead of the send slot. Two epochs places the
/// proposal slot at a value distinct from both `TEST_SLOT` and the proposal epoch's start slot, so
/// the envelope-slot test can rule out both alternatives.
const LOOKAHEAD_EPOCHS: u64 = 2;

/// Serializes the metric tests against each other. They read the same labels of the global
/// prometheus `PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES` counter, so concurrent execution
/// would make their cross-label delta assertions racy. A tokio mutex rather than std because the
/// guard is held across awaits on a multi-thread runtime.
static METRIC_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

fn test_operator_ids() -> [OperatorId; 4] {
    [OperatorId(1), OperatorId(2), OperatorId(3), OperatorId(4)]
}

#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_wait_for_fee_history_without_gating_preparation() {
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let fork_epoch = Epoch::new(LOOKAHEAD_EPOCHS);
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        OperatorId(1),
        HarnessOptions {
            spec: gloas_at_epoch_spec(fork_epoch),
            ..Default::default()
        },
    );

    assert!(harness.validator_store.proposal_data(&pubkey).is_some());
    assert!(
        harness
            .validator_store
            .proposal_data_at_epoch(&pubkey, fork_epoch)
            .is_none(),
        "the latest fee recipient cannot be used before history covers the cutoff"
    );
    let slot = fork_epoch.start_slot(MainnetEthSpec::slots_per_epoch());
    harness
        .validator_store
        .sign_request_auth_v1(
            pubkey,
            RequestAuth {
                data: RequestAuthData::new(b"builder.example".to_vec()).unwrap(),
                slot,
            },
        )
        .await
        .expect("request auth does not use the fee history");
    assert_eq!(
        harness.captured_calls.lock()[0].metadata.kind,
        PartialSignatureKind::RequestAuth
    );
}

#[tokio::test(start_paused = true)]
async fn proposer_preferences_rechecks_fee_after_collection_and_bounds_late_retries() {
    for late_retry in [false, true] {
        let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
        let pubkey = committee.validators[0].public_key;
        let epoch = Epoch::new(LOOKAHEAD_EPOCHS);
        let proposal_slot = epoch.start_slot(MainnetEthSpec::slots_per_epoch());
        let harness = ValidatorStoreTestHarness::new_with_options(
            vec![committee],
            OperatorId(1),
            HarnessOptions {
                spec: gloas_at_epoch_spec(epoch),
                collector_success_delay: Duration::from_secs(4),
                ..Default::default()
            },
        );
        let store = &harness.validator_store;
        store
            .database
            .commit_fee_recipient_range(None, fee_checkpoint(1, 10_000), &[])
            .unwrap();
        let mut preferences =
            create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, proposal_slot);
        preferences.fee_recipient = store
            .proposal_data_at_epoch(&pubkey, epoch)
            .unwrap()
            .fee_recipient
            .unwrap();
        if late_retry {
            harness.slot_clock.set_current_time(
                harness.slot_clock.start_of(proposal_slot).unwrap() - Duration::from_secs(1),
            );
        }

        let pending = store.sign_proposer_preferences(pubkey, preferences);
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(harness.captured_calls.lock().len(), 1);
        if late_retry {
            let result = tokio::time::timeout(Duration::from_secs(2), pending)
                .await
                .unwrap();
            assert!(matches!(
                result,
                Err(Error::SpecificError(
                    SpecificError::SignatureCollectionFailed(CollectionError::CollectionTimeout)
                ))
            ));
        } else {
            store.database.set_fee_recipient_checkpoint_verified(false);
            assert!(matches!(
                pending.await,
                Err(Error::SpecificError(
                    SpecificError::ProposerPreferenceFeeUnavailable
                ))
            ));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_retry_uses_first_gloas_epoch_snapshot_on_reemission() {
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let epoch = Epoch::new(LOOKAHEAD_EPOCHS);
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        OperatorId(1),
        HarnessOptions {
            spec: gloas_at_epoch_spec(epoch),
            ..Default::default()
        },
    );
    let store = &harness.validator_store;
    let (_, cluster) = store.get_validator_and_cluster(pubkey).unwrap();
    let cutoff_slot = Epoch::new(1).start_slot(MainnetEthSpec::slots_per_epoch());
    let cutoff_time = harness.slot_clock.start_of(cutoff_slot).unwrap().as_secs();
    let cutoff = fee_checkpoint(1, cutoff_time);
    let empty = fee_checkpoint(2, cutoff_time + 12);
    let later = fee_checkpoint(3, cutoff_time + 24);
    let before = Address::repeat_byte(0x42);
    let after = Address::repeat_byte(0x43);
    let change = |block: FeeRecipientCheckpoint, recipient| FeeRecipientChange {
        block_number: block.block_number,
        block_timestamp: block.block_timestamp,
        log_index: 3,
        owner: cluster.owner,
        recipient,
    };

    store
        .database
        .commit_fee_recipient_range(None, cutoff, &[change(cutoff, before)])
        .unwrap();
    let lagging = NetworkDatabase::new_in_memory(&pubkey::random_rsa(), "test").unwrap();
    lagging
        .commit_fee_recipient_range(None, cutoff, &[change(cutoff, before)])
        .unwrap();
    assert!(store.proposal_data_at_epoch(&pubkey, epoch).is_none());
    store
        .database
        .commit_fee_recipient_range(Some(cutoff), empty, &[])
        .unwrap();
    let initial = store.proposal_data_at_epoch(&pubkey, epoch).unwrap();
    assert_eq!(initial.fee_recipient, Some(before));
    assert_eq!(
        lagging
            .fee_recipient_at(cluster.owner, cutoff_time)
            .unwrap(),
        None
    );

    store
        .database
        .commit_fee_recipient_range(Some(empty), later, &[change(later, after)])
        .unwrap();
    let retry = store.proposal_data_at_epoch(&pubkey, epoch).unwrap();
    assert_eq!(retry.fee_recipient, initial.fee_recipient);
    let slot = epoch.start_slot(MainnetEthSpec::slots_per_epoch());
    let mut preferences = create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, slot);
    preferences.fee_recipient = retry.fee_recipient.unwrap();
    lagging
        .commit_fee_recipient_range(Some(cutoff), empty, &[])
        .unwrap();
    let mut lagging_preferences = preferences.clone();
    lagging_preferences.fee_recipient = lagging
        .fee_recipient_at(cluster.owner, cutoff_time)
        .unwrap()
        .unwrap();
    assert_eq!(
        expected_signing_root(
            &lagging_preferences,
            &harness.spec,
            harness.genesis_validators_root,
            epoch
        ),
        expected_signing_root(
            &preferences,
            &harness.spec,
            harness.genesis_validators_root,
            epoch
        ),
    );
    let original = store
        .sign_proposer_preferences(pubkey, preferences.clone())
        .await
        .unwrap();
    preferences.dependent_root = Hash256::repeat_byte(0x44);
    let signed = store
        .sign_proposer_preferences(pubkey, preferences.clone())
        .await
        .unwrap();
    assert_eq!(signed.message, preferences);
    assert_ne!(
        signed.message.dependent_root,
        original.message.dependent_root
    );
    assert_eq!(signed.message.fee_recipient, original.message.fee_recipient);

    // The callback's data was buffered by Lighthouse. A changed checkpoint now makes that
    // buffered address ineligible for signing.
    store.database.set_fee_recipient_checkpoint_verified(false);
    assert!(matches!(
        store.sign_proposer_preferences(pubkey, preferences).await,
        Err(Error::SpecificError(
            SpecificError::ProposerPreferenceFeeUnavailable
        ))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_cutoff_saturates_at_genesis() {
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let epoch = Epoch::new(0);
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        OperatorId(1),
        HarnessOptions {
            spec: gloas_at_epoch_spec(epoch),
            ..Default::default()
        },
    );
    let store = &harness.validator_store;
    let (_, cluster) = store.get_validator_and_cluster(pubkey).unwrap();
    store
        .database
        .commit_fee_recipient_range(None, fee_checkpoint(1, 12), &[])
        .unwrap();
    assert_eq!(
        store
            .proposal_data_at_epoch(&pubkey, epoch)
            .unwrap()
            .fee_recipient,
        Some(cluster.owner),
    );
}

/// Builds a `ProposerPreferences` fixture. The store signs whatever it is handed, so a fixed
/// fixture is sufficient; `proposal_slot` is a parameter because it keys the signing domain and
/// the envelope-slot behavior the tests assert on.
fn create_proposer_preferences(validator_index: u64, proposal_slot: Slot) -> ProposerPreferences {
    ProposerPreferences {
        dependent_root: Hash256::from([7u8; 32]),
        proposal_slot,
        validator_index,
        fee_recipient: Address::repeat_byte(0xab),
        target_gas_limit: TEST_GAS_LIMIT,
    }
}

/// Independently recomputes the expected signing root for a `ProposerPreferences` under the
/// `Domain::ProposerPreferences` domain keyed at an explicit `epoch`, using the harness's own
/// `spec` and `genesis_validators_root` (rather than hardcoding a spec / zero root) so the
/// recompute exactly tracks the store's fork selection.
///
/// `epoch` is a parameter, not derived from `proposal_slot`, so a caller can recompute the root
/// under both the proposal epoch (the correct key) and the send epoch (the regressed key) and
/// contrast them. On a spec with a fork boundary between those two epochs the domains differ, which
/// is what makes the "keyed on the proposal epoch, not the send epoch" assertion falsifiable.
fn expected_signing_root(
    preferences: &ProposerPreferences,
    spec: &ChainSpec,
    genesis_validators_root: Hash256,
    epoch: Epoch,
) -> Hash256 {
    let domain = spec.get_domain(
        epoch,
        Domain::ProposerPreferences,
        &spec.fork_at_epoch(epoch),
        genesis_validators_root,
    );
    preferences.signing_root(domain)
}

#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_gas_schedule_uses_proposal_epoch_across_gloas() {
    let first_gloas_epoch = Epoch::new(4);
    let slots_per_epoch = MainnetEthSpec::slots_per_epoch();
    let fork_slot = first_gloas_epoch.start_slot(slots_per_epoch);
    let proposal_slot = fork_slot + 2;
    let mut spec = gloas_at_epoch_spec(first_gloas_epoch);
    let spec_mut = Arc::get_mut(&mut spec).unwrap();
    spec_mut.fulu_fork_epoch = Some(first_gloas_epoch - 1);
    spec_mut.gas_limit_schedule = GasLimitSchedule::new(vec![GasLimitScheduleEntry {
        epoch: first_gloas_epoch,
        gas_limit: 80_000_000,
    }]);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        OperatorId(1),
        HarnessOptions {
            spec,
            gas_limit_overrides: GasLimitOverrides {
                registrations: NonZeroU64::new(30_000_000),
                proposer_preferences: None,
            },
            gas_limit_schedule: GasLimitSchedule::new(vec![
                GasLimitScheduleEntry {
                    epoch: first_gloas_epoch - 1,
                    gas_limit: 42_000_000,
                },
                GasLimitScheduleEntry {
                    epoch: first_gloas_epoch,
                    gas_limit: 200_000_000,
                },
            ]),
            ..Default::default()
        },
    );
    let store = &harness.validator_store;
    assert_eq!(
        store
            .proposal_data_at_epoch(&pubkey, first_gloas_epoch - 1)
            .unwrap()
            .gas_limit,
        42_000_000
    );

    let (_, cluster) = store.get_validator_and_cluster(pubkey).unwrap();
    let cutoff_slot = first_gloas_epoch
        .saturating_sub(harness.spec.min_seed_lookahead)
        .start_slot(slots_per_epoch);
    let cutoff_time = harness.slot_clock.start_of(cutoff_slot).unwrap().as_secs();
    let cutoff = fee_checkpoint(1, cutoff_time);
    let covered = fee_checkpoint(2, cutoff_time + 12);
    let later = fee_checkpoint(3, cutoff_time + 24);
    let cutoff_fee = Address::repeat_byte(0x42);
    let later_fee = Address::repeat_byte(0x43);
    let change = |block: FeeRecipientCheckpoint, recipient| FeeRecipientChange {
        block_number: block.block_number,
        block_timestamp: block.block_timestamp,
        log_index: 0,
        owner: cluster.owner,
        recipient,
    };

    store
        .database
        .commit_fee_recipient_range(None, cutoff, &[change(cutoff, cutoff_fee)])
        .unwrap();
    assert!(
        store
            .proposal_data_at_epoch(&pubkey, first_gloas_epoch)
            .is_none()
    );
    store
        .database
        .commit_fee_recipient_range(Some(cutoff), covered, &[])
        .unwrap();

    for (send_slot, dependent_root) in [(fork_slot - 1, 7), (fork_slot, 8)] {
        harness.slot_clock.set_slot(send_slot.as_u64());
        if send_slot == fork_slot {
            store
                .database
                .commit_fee_recipient_range(Some(covered), later, &[change(later, later_fee)])
                .unwrap();
        }
        let proposal_data = store
            .proposal_data_at_epoch(&pubkey, proposal_slot.epoch(slots_per_epoch))
            .unwrap();
        let preferences = ProposerPreferences {
            dependent_root: Hash256::repeat_byte(dependent_root),
            proposal_slot,
            validator_index: proposal_data.validator_index.unwrap(),
            fee_recipient: proposal_data.fee_recipient.unwrap(),
            target_gas_limit: proposal_data.gas_limit,
        };
        let signed = store
            .sign_proposer_preferences(pubkey, preferences)
            .await
            .unwrap();

        assert_eq!(
            (
                signed.message.fee_recipient,
                signed.message.target_gas_limit
            ),
            (cutoff_fee, 200_000_000)
        );
        assert_eq!(
            harness.captured_calls.lock().last().unwrap().signing_root,
            expected_signing_root(
                &signed.message,
                &harness.spec,
                harness.genesis_validators_root,
                first_gloas_epoch,
            )
        );
    }
    let calls = harness.captured_calls.lock();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].signing_root, calls[1].signing_root);
}

#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_gas_overrides_are_independent_of_legacy_proposal_data() {
    let epoch = Epoch::new(0);
    let scheduled = 200_000_000;
    let mut spec = gloas_at_genesis_spec();
    Arc::get_mut(&mut spec).unwrap().gas_limit_schedule =
        GasLimitSchedule::new(vec![GasLimitScheduleEntry {
            epoch,
            gas_limit: 80_000_000,
        }]);
    // (registrations override, proposer preferences override, schedule present, expected
    // registration gas limit, expected proposer preference gas limit); zero means no override.
    for (registrations, proposer_preferences, has_schedule, expected_legacy, expected_preference) in [
        (0, 0, false, 36_000_000, 36_000_000),
        (0, 0, true, 36_000_000, scheduled),
        (60_000_000, 0, true, 60_000_000, scheduled),
        (0, 60_000_000, true, 36_000_000, 60_000_000),
        (60_000_000, 36_000_000, true, 60_000_000, 36_000_000),
        (0, 300_000_000, true, 36_000_000, 300_000_000),
    ] {
        let gas_limit_overrides = GasLimitOverrides {
            registrations: NonZeroU64::new(registrations),
            proposer_preferences: NonZeroU64::new(proposer_preferences),
        };
        let schedule = if has_schedule {
            GasLimitSchedule::new(vec![GasLimitScheduleEntry {
                epoch,
                gas_limit: scheduled,
            }])
        } else {
            GasLimitSchedule::default()
        };
        let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
        let pubkey = committee.validators[0].public_key;
        let harness = ValidatorStoreTestHarness::new_with_options(
            vec![committee],
            OperatorId(1),
            HarnessOptions {
                spec: Arc::clone(&spec),
                gas_limit_overrides,
                gas_limit_schedule: schedule,
                ..Default::default()
            },
        );
        let store = &harness.validator_store;
        store
            .database
            .commit_fee_recipient_range(None, fee_checkpoint(1, 12), &[])
            .unwrap();

        assert_eq!(
            store.proposal_data(&pubkey).unwrap().gas_limit,
            expected_legacy,
            "{gas_limit_overrides:?} schedule {has_schedule}"
        );
        assert_eq!(
            store
                .proposal_data_at_epoch(&pubkey, epoch)
                .unwrap()
                .gas_limit,
            expected_preference,
            "{gas_limit_overrides:?} schedule {has_schedule}"
        );
    }
}

// ==================== Success / signing-root tests ====================

/// `sign_proposer_preferences` collects a single-validator signature and echoes the input back in
/// the resulting message, committing to the `ProposerPreferences` under the `ProposerPreferences`
/// domain keyed by the proposal slot's epoch.
///
/// Uses a lookahead `proposal_slot` (LOOKAHEAD_EPOCHS ahead of the send slot) so the recomputed
/// domain epoch is `epoch(proposal_slot)` for a *future* slot, not the send slot's epoch.
/// Critically, the harness runs on a spec with Gloas activated exactly at `LOOKAHEAD_EPOCHS`, so a
/// fork boundary sits strictly between the send epoch (0, genesis fork version) and the proposal
/// epoch (`LOOKAHEAD_EPOCHS`, Gloas fork version). Those two fork versions produce byte-distinct
/// signing domains, so the test can both (a) assert the observed root matches a recompute keyed at
/// the proposal epoch and (b) assert it does NOT match a recompute keyed at the send epoch.
/// Assertion (b) is the falsifiability guard: a regression to keying the domain on the send epoch
/// would flip it, whereas under `ChainSpec::mainnet()` (send and proposal epochs both pre-Altair)
/// both epochs share the genesis fork version and the guard could not distinguish them.
///
/// It also asserts `call.metadata.slot` (the value captured at the collector boundary, which
/// `create_message` copies verbatim into `PartialSignatureMessages.slot`) equals
/// `preferences.proposal_slot`, the SIP-94 §5/§7 wire-slot invariant.
#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_reconstruction_threshold() {
    // Arrange
    let our_operator_id = OperatorId(1);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    // Gloas at epoch LOOKAHEAD_EPOCHS puts a fork boundary strictly inside the lookahead window, so
    // the proposal epoch (Gloas) and the send epoch (genesis) resolve to different signing domains.
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        our_operator_id,
        HarnessOptions {
            spec: gloas_at_epoch_spec(Epoch::new(LOOKAHEAD_EPOCHS)),
            ..Default::default()
        },
    );
    // A future proposal slot so `epoch(proposal_slot)` differs from the send slot's epoch; with the
    // Gloas boundary at LOOKAHEAD_EPOCHS, `epoch(proposal_slot) == LOOKAHEAD_EPOCHS` is the Gloas
    // epoch while the send epoch (0) stays on the genesis fork version.
    let future_proposal_slot =
        Slot::new(TEST_SLOT + MainnetEthSpec::slots_per_epoch() * LOOKAHEAD_EPOCHS);
    let preferences =
        create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, future_proposal_slot);
    let (_, cluster) = harness
        .validator_store
        .get_validator_and_cluster(pubkey)
        .unwrap();
    harness
        .validator_store
        .database
        .commit_fee_recipient_range(
            None,
            fee_checkpoint(2, 10_000),
            &[FeeRecipientChange {
                block_number: 1,
                log_index: 0,
                block_timestamp: 1,
                owner: cluster.owner,
                recipient: preferences.fee_recipient,
            }],
        )
        .unwrap();

    // Act
    let result = harness
        .validator_store
        .sign_proposer_preferences(pubkey, preferences.clone())
        .await;

    // Assert
    let signed = result.expect("proposer preferences signing should succeed");
    assert_eq!(
        signed.message, preferences,
        "signed message should echo the input preferences unchanged"
    );

    let captured = harness.captured_calls.lock();
    assert_eq!(
        captured.len(),
        1,
        "expected exactly one sign_and_collect call"
    );
    let call = &captured[0];
    match &call.requester {
        SignatureRequester::SingleValidator {
            pubkey: requester_pubkey,
        } => assert_eq!(
            *requester_pubkey, pubkey,
            "collection should be requested for the signing validator"
        ),
        other => panic!("expected SignatureRequester::SingleValidator, got: {other:?}"),
    }
    assert_eq!(
        call.metadata.kind,
        PartialSignatureKind::ProposerPreferences,
        "partial signature messages should be tagged with the ProposerPreferences kind"
    );
    assert_eq!(
        call.metadata.role,
        Role::ProposerPreferences,
        "the network message should be routed under the ProposerPreferences role"
    );
    // `call.metadata.slot` (captured at the collector boundary) must equal `proposal_slot`: SIP-94
    // §5/§7 pins the wire slot to the slot being proposed, and #1062 validates proposer assignment
    // against it. `create_message` copies this value verbatim into `PartialSignatureMessages.slot`.
    assert_eq!(
        call.metadata.slot, preferences.proposal_slot,
        "the collected partial-signature slot should equal the proposal slot"
    );

    // Recompute the root independently to lock the ProposerPreferences-specific signing decisions
    // that no other test covers: the `Domain::ProposerPreferences` choice, the epoch keyed off
    // `proposal_slot`, and the signed object being the `ProposerPreferences` itself. Recompute
    // under both epochs and assert the observed root matches the proposal epoch but NOT the send
    // epoch. The inequality is meaningful only because the Gloas boundary at LOOKAHEAD_EPOCHS makes
    // the two epochs' domains differ; a regression to send-epoch keying would satisfy the first
    // assert but fail on flipping to match the second recompute.
    let slots_per_epoch = MainnetEthSpec::slots_per_epoch();
    let proposal_epoch = preferences.proposal_slot.epoch(slots_per_epoch);
    let send_epoch = Slot::new(TEST_SLOT).epoch(slots_per_epoch);
    let expected_root = expected_signing_root(
        &preferences,
        &harness.spec,
        harness.genesis_validators_root,
        proposal_epoch,
    );
    assert_eq!(
        call.signing_root, expected_root,
        "signing root should commit to the proposer preferences under the ProposerPreferences \
         domain keyed by the proposal slot's epoch"
    );
    let send_epoch_root = expected_signing_root(
        &preferences,
        &harness.spec,
        harness.genesis_validators_root,
        send_epoch,
    );
    assert_ne!(
        call.signing_root, send_epoch_root,
        "signing root must NOT be keyed by the send slot's epoch: the proposal epoch (Gloas) and \
         the send epoch (genesis) yield different domains, so send-epoch keying is observable here"
    );
}

/// The partial-signature collection is scheduled at the future `proposal_slot` carried in the
/// body, NOT at the current send slot (`slot_clock.now()`) and NOT at the proposal epoch's start
/// slot. SIP-94 §5/§7 pins the on-wire `PartialSignatureMessages.slot` to `proposal_slot` itself
/// (one runner per proposal slot, matching ssv-spec's `msg.Slot == duty.DutySlot()`). Peers accept
/// the future slot via the ProposerPreferences role's earliness allowance and validate proposer
/// assignment against it (#1062); keying the collector to `proposal_slot` also keeps it alive until
/// `proposal_slot + 1` passes, so lookahead emissions no longer race a 1-slot arrival window. This
/// is the opposite rationale of the earlier send-slot design.
#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_envelope_slot_is_proposal_slot() {
    // Arrange
    let our_operator_id = OperatorId(1);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let harness = ValidatorStoreTestHarness::new(vec![committee], our_operator_id);

    // A proposal LOOKAHEAD_EPOCHS in the future: distinct from the send slot AND from that future
    // epoch's start slot, so the assertions below can rule out both alternatives.
    let future_proposal_slot =
        Slot::new(TEST_SLOT + MainnetEthSpec::slots_per_epoch() * LOOKAHEAD_EPOCHS);
    let preferences =
        create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, future_proposal_slot);

    // Act
    let result = harness
        .validator_store
        .sign_proposer_preferences(pubkey, preferences.clone())
        .await;

    // Assert
    result.expect("proposer preferences signing should succeed for a future proposal slot");

    let captured = harness.captured_calls.lock();
    assert_eq!(
        captured.len(),
        1,
        "expected exactly one sign_and_collect call"
    );
    let call = &captured[0];

    // `call.metadata.slot` (captured at the collector boundary) must be the future `proposal_slot`
    // (SIP-94 §5/§7). `create_message` copies it verbatim into `PartialSignatureMessages.slot`, so
    // the on-wire slot equals the slot the preference targets: this is what peers validate proposer
    // assignment against (#1062) and what keeps the collector alive until `proposal_slot + 1`.
    assert_eq!(
        call.metadata.slot, preferences.proposal_slot,
        "collection should be scheduled at the future proposal slot"
    );
    // Explicitly rule out the two rejected alternatives: the current send slot and the proposal
    // epoch's start slot. `LOOKAHEAD_EPOCHS >= 1` guarantees `proposal_slot` differs from both.
    assert_ne!(
        call.metadata.slot,
        Slot::new(TEST_SLOT),
        "the envelope slot must NOT be the current send slot (slot_clock.now())"
    );
    let proposal_epoch_start = preferences
        .proposal_slot
        .epoch(MainnetEthSpec::slots_per_epoch())
        .start_slot(MainnetEthSpec::slots_per_epoch());
    assert_ne!(
        call.metadata.slot, proposal_epoch_start,
        "the envelope slot must NOT be the proposal epoch's start slot"
    );
}

// ==================== Failure classification / metrics tests ====================

/// A collection failure that classifies as `NoSignature` propagates the real
/// `SignatureCollectionFailed` error (not `Unsupported`) and increments the
/// `insufficient_partial_signatures` reconstruction-failure metric exactly once.
///
/// Log-field assertion path: the codebase has no tracing/log-capture utility (no `tracing-test`
/// dependency, no `logs_contain`/subscriber-capture helper), so we deliberately do NOT build
/// fragile tracing infrastructure. The warn-log fields (validator index, proposal slot,
/// `target_gas_limit`, `dependent_root`, signing root) and the `insufficient_partial_signatures`
/// metric increment are emitted by the *same* `NoSignature` match arm in
/// `report_proposer_preferences_collection_failure`, so the metric increment proves that warn
/// branch executed; the log-field assertion is covered indirectly.
#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_insufficient_partial_signatures_warns_and_metrics() {
    // The global prometheus registry makes cross-label delta assertions racy between the two
    // metric tests, so they serialize against each other.
    let _guard = METRIC_TEST_LOCK.lock().await;

    // Arrange
    let our_operator_id = OperatorId(1);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        our_operator_id,
        HarnessOptions {
            // QueueClosedError classifies as the NoSignature / insufficient-partial-signatures
            // class.
            collector_failure: Some(CollectionError::QueueClosedError),
            disable_slashing_protection: true,
            ..Default::default()
        },
    );
    let preferences =
        create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, Slot::new(TEST_SLOT));

    // The metric lives in the global prometheus registry shared by every test in the process, so
    // we assert on deltas. The infra metric test also touches these labels, so the deltas are only
    // reliable because both tests hold `METRIC_TEST_LOCK`; future failure tests must join that
    // serialization or use distinct labels.
    let metric = crate::metrics::PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES
        .as_ref()
        .expect("metric should be created");
    let insufficient_counter = metric.with_label_values(&[
        crate::metrics::PROPOSER_PREFERENCES_FAILURE_INSUFFICIENT_PARTIAL_SIGNATURES,
    ]);
    let infra_counter =
        metric.with_label_values(&[crate::metrics::PROPOSER_PREFERENCES_FAILURE_INFRA]);
    let insufficient_before = insufficient_counter.get();
    let infra_before = infra_counter.get();

    // Act
    let result = harness
        .validator_store
        .sign_proposer_preferences(pubkey, preferences)
        .await;

    // Assert
    assert!(
        matches!(
            result,
            Err(Error::SpecificError(
                SpecificError::SignatureCollectionFailed(CollectionError::QueueClosedError)
            ))
        ),
        "expected QueueClosedError surfaced as SignatureCollectionFailed (the real error, not \
         Unsupported), got: {result:?}"
    );
    assert_eq!(
        insufficient_counter.get() - insufficient_before,
        1,
        "QueueClosedError should increment the insufficient_partial_signatures reconstruction-failure \
         metric once"
    );
    // Pins the classification boundary: QueueClosedError is a NoSignature-class failure and must
    // NOT be attributed to the infra bucket. A regression that reclassified it as infra would flip
    // this zero delta.
    assert_eq!(
        infra_counter.get() - infra_before,
        0,
        "QueueClosedError must not leak into the infra reconstruction-failure metric"
    );
}

/// An infrastructure collection failure (`EmptySignature`) propagates the real
/// `SignatureCollectionFailed` error and increments the `infra` reconstruction-failure metric,
/// leaving the `insufficient_partial_signatures` metric untouched.
///
/// This gives the `Infra` arm of `report_proposer_preferences_collection_failure` its first
/// coverage and pins the classification boundary: the zero delta on
/// `insufficient_partial_signatures` proves an infra failure does not drift into the
/// observation-divergence bucket (whose value is an upper bound on the true divergence rate, so a
/// leak would silently inflate it).
#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_infra_failure_increments_infra_metric() {
    // Reads the same global prometheus labels as the other failure test, so it joins the same
    // serialization; the cross-label zero-delta reads are only reliable under this lock.
    let _guard = METRIC_TEST_LOCK.lock().await;

    // Arrange
    let our_operator_id = OperatorId(1);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        our_operator_id,
        HarnessOptions {
            // EmptySignature classifies as the infra failure class.
            collector_failure: Some(CollectionError::EmptySignature),
            disable_slashing_protection: true,
            ..Default::default()
        },
    );
    let preferences =
        create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, Slot::new(TEST_SLOT));

    let metric = crate::metrics::PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES
        .as_ref()
        .expect("metric should be created");
    let infra_counter =
        metric.with_label_values(&[crate::metrics::PROPOSER_PREFERENCES_FAILURE_INFRA]);
    let insufficient_counter = metric.with_label_values(&[
        crate::metrics::PROPOSER_PREFERENCES_FAILURE_INSUFFICIENT_PARTIAL_SIGNATURES,
    ]);
    let infra_before = infra_counter.get();
    let insufficient_before = insufficient_counter.get();

    // Act
    let result = harness
        .validator_store
        .sign_proposer_preferences(pubkey, preferences)
        .await;

    // Assert
    assert!(
        matches!(
            result,
            Err(Error::SpecificError(
                SpecificError::SignatureCollectionFailed(CollectionError::EmptySignature)
            ))
        ),
        "expected EmptySignature surfaced as SignatureCollectionFailed, got: {result:?}"
    );
    assert_eq!(
        infra_counter.get() - infra_before,
        1,
        "EmptySignature should increment the infra reconstruction-failure metric once"
    );
    // The zero delta pins the classification boundary: an infra variant drifting into the
    // insufficient_partial_signatures bucket would silently inflate the divergence estimate.
    assert_eq!(
        insufficient_counter.get() - insufficient_before,
        0,
        "infra failures must not leak into the insufficient_partial_signatures divergence metric"
    );
}

/// A collection that never reaches quorum must fail per-validator with a *bounded* timeout and must
/// never hang the caller indefinitely (issue #1063 AC7). The mock collector captures the call and
/// then returns a future that never resolves, so the only way `sign_proposer_preferences` can
/// return is the production `tokio::time::timeout` elapsing after
/// `spec.get_slot_duration() * PROPOSER_PREFERENCES_COLLECTION_TIMEOUT_SLOTS` (= 24s under the
/// harness's mainnet spec). On elapse it synthesizes
/// `CollectionError::CollectionTimeout`, which classifies as the NoSignature bucket and increments
/// the `insufficient_partial_signatures` reconstruction-failure metric.
///
/// Falsifiability guard (intrinsic, no extra assertion needed): were the production
/// `tokio::time::timeout` removed, this test would hang forever awaiting the pending collector
/// future instead of returning `CollectionTimeout`. Completing at all — and returning the timeout
/// error — is exactly the "never hangs the caller" behavior AC7 requires.
///
/// Timing: `#[tokio::test(start_paused = true)]` runs on the current-thread runtime with a paused,
/// auto-advancing clock. Neither the harness constructor nor the `sign_proposer_preferences` path
/// spawns a background task that keeps the runtime busy, so once the call awaits the timeout the
/// runtime goes idle and tokio auto-advances virtual time straight to the 24s deadline. The 24s
/// therefore elapse in ~0 real time (verified via a wall-clock guard on the suite run), so no
/// manual `tokio::time::advance` is required.
#[tokio::test(start_paused = true)]
async fn proposer_preferences_no_quorum_hits_bounded_timeout() {
    // Reads the same global prometheus labels as the other failure tests, so it joins the same
    // serialization; the cross-label delta reads are only reliable under this lock.
    let _guard = METRIC_TEST_LOCK.lock().await;

    // Arrange
    let our_operator_id = OperatorId(1);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        our_operator_id,
        HarnessOptions {
            // The collector captures the call and then never resolves, so only the production
            // collection timeout can unblock the caller.
            collector_hangs: true,
            disable_slashing_protection: true,
            ..Default::default()
        },
    );
    let preferences =
        create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, Slot::new(TEST_SLOT));
    // Genesis-epoch proposals have no preceding peer-emission window, so this real bounded
    // timeout must remain reportable even though the harness clock starts at slot 1.
    assert_eq!(
        preferences
            .proposal_slot
            .epoch(MainnetEthSpec::slots_per_epoch()),
        Epoch::new(0)
    );

    let metric = crate::metrics::PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES
        .as_ref()
        .expect("metric should be created");
    let insufficient_counter = metric.with_label_values(&[
        crate::metrics::PROPOSER_PREFERENCES_FAILURE_INSUFFICIENT_PARTIAL_SIGNATURES,
    ]);
    let infra_counter =
        metric.with_label_values(&[crate::metrics::PROPOSER_PREFERENCES_FAILURE_INFRA]);
    let insufficient_before = insufficient_counter.get();
    let infra_before = infra_counter.get();

    // Act
    let result = harness
        .validator_store
        .sign_proposer_preferences(pubkey, preferences)
        .await;

    // Assert
    assert!(
        matches!(
            result,
            Err(Error::SpecificError(
                SpecificError::SignatureCollectionFailed(CollectionError::CollectionTimeout)
            ))
        ),
        "a no-quorum collection must surface CollectionTimeout via the bounded collection timeout, \
         got: {result:?}"
    );
    assert_eq!(
        insufficient_counter.get() - insufficient_before,
        1,
        "CollectionTimeout should increment the insufficient_partial_signatures reconstruction-failure \
         metric once (NoSignature bucket)"
    );
    // Pins the classification boundary: a bounded-timeout no-quorum is a NoSignature-class failure
    // and must NOT be attributed to the infra bucket.
    assert_eq!(
        infra_counter.get() - infra_before,
        0,
        "CollectionTimeout must not leak into the infra reconstruction-failure metric"
    );
    // The collection attempt must have started (the call was captured) before the collector hung,
    // proving the timeout wrapped an in-flight collection rather than short-circuiting earlier.
    let captured = harness.captured_calls.lock();
    assert_eq!(
        captured.len(),
        1,
        "exactly one sign_and_collect call should have been captured before the collector hung"
    );
}

/// Allow one slot of grace from the slot from which peers are expected to have emitted
/// (SIP-94 §5), then report timeouts again. Mainnet cases cover two proposal epochs, an offset
/// within the second epoch, and a future proposal in the current epoch, whose grace has elapsed.
#[tokio::test(start_paused = true)]
async fn proposer_preferences_timeout_reporting_starts_after_peer_emission_grace() {
    let _guard = METRIC_TEST_LOCK.lock().await;
    let metric = crate::metrics::PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES
        .as_ref()
        .expect("metric should be created");
    let insufficient_counter = metric.with_label_values(&[
        crate::metrics::PROPOSER_PREFERENCES_FAILURE_INSUFFICIENT_PARTIAL_SIGNATURES,
    ]);
    let infra_counter =
        metric.with_label_values(&[crate::metrics::PROPOSER_PREFERENCES_FAILURE_INFRA]);
    // (proposal slot, clock slot, expected peer-emission slot, pending)
    let cases = [
        (32, 14, 15, true),
        (32, 15, 15, true),
        (32, 16, 15, false),
        (65, 46, 47, true),
        (65, 47, 47, true),
        (65, 48, 47, false),
        (33, 32, 15, false),
    ];

    for (proposal_slot, now, peers_expected_from_slot, pending) in cases {
        let proposal_slot = Slot::new(proposal_slot);
        let peers_expected_from_slot = Slot::new(peers_expected_from_slot);
        // Arrange: inject the timeout directly so the manual clock alone selects the
        // reporting boundary, without coupling it to Tokio's collection timer.
        let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
        let pubkey = committee.validators[0].public_key;
        let harness = ValidatorStoreTestHarness::new_with_options(
            vec![committee],
            OperatorId(1),
            HarnessOptions {
                collector_failure: Some(CollectionError::CollectionTimeout),
                ..Default::default()
            },
        );
        harness
            .slot_clock
            .set_current_time(Duration::from_secs(now * SLOT_DURATION_SECS));
        let insufficient_before = insufficient_counter.get();
        let infra_before = infra_counter.get();

        // Act
        let result = harness
            .validator_store
            .sign_proposer_preferences(
                pubkey,
                create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, proposal_slot),
            )
            .await;

        // Assert
        assert_eq!(
            insufficient_counter.get() - insufficient_before,
            u64::from(!pending),
            "proposal {proposal_slot}, clock {now}: only timeouts after peer-emission grace are failures"
        );
        assert_eq!(
            infra_counter.get() - infra_before,
            0,
            "proposal {proposal_slot}, clock {now}: a timeout is never an infrastructure failure"
        );
        if pending {
            assert!(
                matches!(
                    result,
                    Err(Error::SpecificError(SpecificError::CollectionPendingPeerEmission {
                        proposal_slot: pending_proposal_slot,
                        peers_expected_from_slot: pending_cutoff,
                    })) if pending_proposal_slot == proposal_slot
                        && pending_cutoff == peers_expected_from_slot
                ),
                "proposal {proposal_slot}, clock {now}: expected pending peer emission, got: {result:?}"
            );
        } else {
            assert!(
                matches!(
                    result,
                    Err(Error::SpecificError(
                        SpecificError::SignatureCollectionFailed(
                            CollectionError::CollectionTimeout
                        )
                    ))
                ),
                "proposal {proposal_slot}, clock {now}: expected CollectionTimeout, got: {result:?}"
            );
        }
    }
}

/// An elapsed proposal slot is declined before any collection work: the call resolves on its very
/// first poll (there is no await ahead of the decline) with the same `CollectionTimeout` error
/// shape a timeout produces, the collector is never invoked (zero captured calls, so no partial
/// signature is broadcast), and neither reconstruction-failure label moves (declines bypass
/// `report_proposer_preferences_collection_failure`).
///
/// Why declining matters: after a restart, the Lighthouse proposer-preferences service re-signs
/// every unpublished current-epoch duty including elapsed slots (its `preferences_to_publish`
/// filters on the published set only, which a restart empties). Quorum for an elapsed slot is
/// unreachable, so without the decline each such duty would burn the full
/// `PROPOSER_PREFERENCES_COLLECTION_TIMEOUT_SLOTS` bound sequentially in LH's per-validator loop
/// and pollute the divergence metric with structural noise. Only strictly earlier slots decline;
/// an equal-to-current slot still collects, which this module's TEST_SLOT-based tests exercise.
///
/// Joins `METRIC_TEST_LOCK` because the zero-delta assertions read the same global labels the
/// other metric tests assert deltas on.
#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_elapsed_slot_declines_without_collection() {
    let _guard = METRIC_TEST_LOCK.lock().await;

    // Arrange. The hanging collector is a tripwire, not a timing device: if the decline
    // regressed, the first poll would start a collection and come back Pending, tripping the
    // first-poll panic below instead of quietly succeeding against the mock.
    let our_operator_id = OperatorId(1);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        our_operator_id,
        HarnessOptions {
            collector_hangs: true,
            disable_slashing_protection: true,
            ..Default::default()
        },
    );
    // Strictly before the clock's current slot (the harness clock sits inside TEST_SLOT = 1, so
    // this does not underflow). Equal slots are NOT declined; only strictly earlier ones.
    let elapsed_slot = Slot::new(TEST_SLOT - 1);
    let preferences = create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, elapsed_slot);

    let metric = crate::metrics::PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES
        .as_ref()
        .expect("metric should be created");
    let insufficient_counter = metric.with_label_values(&[
        crate::metrics::PROPOSER_PREFERENCES_FAILURE_INSUFFICIENT_PARTIAL_SIGNATURES,
    ]);
    let infra_counter =
        metric.with_label_values(&[crate::metrics::PROPOSER_PREFERENCES_FAILURE_INFRA]);
    let insufficient_before = insufficient_counter.get();
    let infra_before = infra_counter.get();

    // Act: poll by hand to pin that the decline resolves without any await.
    let fut = harness
        .validator_store
        .sign_proposer_preferences(pubkey, preferences);
    tokio::pin!(fut);
    let Poll::Ready(result) = futures::poll!(fut.as_mut()) else {
        panic!("an elapsed-slot decline must fail on the first poll");
    };

    // Assert
    assert!(
        matches!(
            result,
            Err(Error::SpecificError(
                SpecificError::SignatureCollectionFailed(CollectionError::CollectionTimeout)
            ))
        ),
        "an elapsed proposal slot must decline with the CollectionTimeout error shape, got: \
         {result:?}"
    );
    assert!(
        harness.captured_calls.lock().is_empty(),
        "an elapsed-slot decline must never reach the collector (no partial signature broadcast)"
    );
    assert_eq!(
        insufficient_counter.get() - insufficient_before,
        0,
        "a decline must not increment the insufficient_partial_signatures reconstruction-failure \
         label"
    );
    assert_eq!(
        infra_counter.get() - infra_before,
        0,
        "a decline must not increment the infra reconstruction-failure label"
    );
}

// ==================== Slashing-protection tests ====================

/// `sign_proposer_preferences` succeeds with slashing protection enabled, proving the path never
/// consults the slashing DB.
///
/// Tripwire mechanism: the harness slashing DB is created empty and no validator is ever
/// registered in it, so any slashing-protection check would fail for an unregistered validator. If
/// such a check were ever added to this code path, this call would flip from Ok to Err, which makes
/// the success assertion a real behavioral assertion rather than a tautology. No metric lock is
/// needed: this test reads no global prometheus labels.
#[tokio::test(flavor = "multi_thread")]
async fn proposer_preferences_does_not_touch_slashing_db() {
    // Arrange
    let our_operator_id = OperatorId(1);
    let committee = create_committee_setup(&test_operator_ids(), 1, STARTING_VALIDATOR_INDEX);
    let pubkey = committee.validators[0].public_key;
    let harness = ValidatorStoreTestHarness::new_with_options(
        vec![committee],
        our_operator_id,
        HarnessOptions {
            collector_failure: None,
            disable_slashing_protection: false,
            ..Default::default()
        },
    );
    let preferences =
        create_proposer_preferences(STARTING_VALIDATOR_INDEX as u64, Slot::new(TEST_SLOT));

    // Act
    let result = harness
        .validator_store
        .sign_proposer_preferences(pubkey, preferences.clone())
        .await;

    // Assert
    let signed = result.expect("signing should succeed despite slashing protection being enabled");
    assert_eq!(
        signed.message, preferences,
        "signed message should echo the input preferences unchanged"
    );
}
