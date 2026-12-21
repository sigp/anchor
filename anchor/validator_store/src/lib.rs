mod aggregator_post_consensus;
mod envelope;
mod instrumentation;
pub mod metadata_service;
mod metrics;
pub mod registration_service;
use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    future::Future,
    num::{NonZeroU64, NonZeroUsize},
    str::from_utf8,
    sync::{Arc, LazyLock},
    time::Duration,
};

use bls::{AggregateSignature, PublicKeyBytes, SecretKey, Signature};
use builder_types::{RequestAuth, SignedRequestAuth};
use database::{NetworkDatabase, NonUniqueIndex, UniqueIndex};
use eth2::types::{BlockContents, BlockContentsTuple, FullBlockContents, PublishBlockRequest};
use fork::{Fork, ForkSchedule};
use futures::{
    Stream, StreamExt,
    future::{Either, join_all},
    stream,
    stream::FuturesUnordered,
};
use lru::LruCache;
use openssl::{
    pkey::Private,
    rsa::{Padding, Rsa},
};
use parking_lot::Mutex;
use qbft::Completed;
use qbft_manager::{
    AggregatorCommitteeInstanceId, CommitteeInstanceId, ConsensusDecider, ProposerInstanceId,
    QbftError, QbftManager, TimeoutMode, ValidatorDutyKind,
};
use safe_arith::{ArithError, SafeArith};
use signature_collector::{
    CollectionError, SignatureCollecting, SignatureMetadata, SignatureRequester,
    SyncCommitteeBatchEntry, ValidatorSigningData,
};
use slashing_protection::{CheckSlashability, NotSafe, Safe, SlashingDatabase};
use slot_clock::SlotClock;
use ssv_types::{
    Cluster, ClusterId, CommitteeId, ENCRYPTED_KEY_LENGTH, IndexSet, MAX_SYNC_COMMITTEE_POSITIONS,
    OperatorId, ValidatorIndex, ValidatorMetadata,
    consensus::{
        AggregatorCommitteeConsensusData, AggregatorCommitteeDataValidator, BEACON_ROLE_AGGREGATOR,
        BEACON_ROLE_PROPOSER, BEACON_ROLE_SYNC_COMMITTEE_CONTRIBUTION, BeaconVote,
        BeaconVoteValidator, BidFeeRecipientError, Contribution, ContributionWrapper,
        Contributions, DataVersion, ForkDecodeError, GloasBeaconVote, GloasBeaconVoteValidator,
        GloasProposalData, ProposerConsensusData, ProposerConsensusDataValidator, QbftData,
        SelectionProofBatchId, ValidatorDuty, validate_bid_fee_recipient,
    },
    msgid::Role,
    partial_sig::PartialSignatureKind,
    try_to_variable_list,
    typenum::Unsigned,
};
use ssz::{Decode, DecodeError, Encode};
use task_executor::TaskExecutor;
use tokio::{
    select,
    sync::{Barrier, RwLock, watch},
    time::{Instant, sleep},
};
use tracing::{Instrument, Span, debug, error, field, info, info_span, trace, warn};
use tree_hash::TreeHash;
use types::{
    AbstractExecPayload, Address, AggregateAndProof, BeaconBlock, BeaconBlockRef, BlindedPayload,
    ChainSpec, Checkpoint, ContributionAndProof, Domain, Epoch, EthSpec, ExecutionBlockHash,
    ExecutionPayloadEnvelope, ForkName, FullPayload, GasLimitSchedule, Graffiti, Hash256,
    PayloadAttestationData, PayloadAttestationMessage, ProposerPreferences, SelectionProof,
    SignedAggregateAndProof, SignedBeaconBlock, SignedBlindedBeaconBlock,
    SignedContributionAndProof, SignedExecutionPayloadEnvelope, SignedProposerPreferences,
    SignedRoot, SignedValidatorRegistrationData, SignedVoluntaryExit, SigningData,
    SingleAttestation, Slot, SlotData, SyncAggregatorSelectionData, SyncCommitteeContribution,
    SyncCommitteeMessage, SyncSelectionProof, SyncSubnetId, ValidatorRegistrationData,
    VoluntaryExit, consts::gloas::BUILDER_INDEX_SELF_BUILD,
};
use validator_metrics::IntCounterVec;
use validator_store::{
    AggregateToSign, AttestationToSign, ContributionToSign, DoppelgangerStatus,
    Error as ValidatorStoreError, ProposalData, SignedBlock, SyncMessageToSign, UnsignedBlock,
    ValidatorStore,
};

use crate::{
    aggregator_post_consensus::AggregatorPostConsensusShared,
    envelope::BlindedExecutionPayloadEnvelope, instrumentation::CollectionFailureClass,
};

/// Number of epochs of slashing protection history to keep.
///
/// This acts as a maximum safe-guard against clock drift.
const SLASHING_PROTECTION_HISTORY_EPOCHS: u64 = 512;

/// Number of slots a decided block root stays readable.
const MAX_DECIDED_ROOT_AGE_SLOTS: u64 = 4;

/// Key for the decided-block handoff store.
///
/// The store serves many validators, so the slot alone cannot identify a duty.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct DecidedBlockKey {
    validator: PublicKeyBytes,
    slot: Slot,
}

/// Immutable proposer decision commitments and local ownership for envelope publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecidedBlockContext {
    pub payload_root: Hash256,
    pub beacon_block_root: Hash256,
    pub parent_block_root: Hash256,
    pub execution_requests_root: Hash256,
    pub builder_index: u64,
    /// The decided bid's execution `block_hash`. Only the builder can check it (it requires
    /// the full payload), guarding the honest builder path against a stale or inconsistent
    /// local BN response that repeats the expected beacon root over a different payload.
    pub block_hash: ExecutionBlockHash,
    /// True if this operator's local block proposal was the decided block. Operator-local
    /// (never crosses the wire), excluded from conflict identity, and merged with OR on
    /// re-record: a repeat duty invocation can supply a different local candidate while
    /// QBFT returns the already-decided value, so the bit is monotonic rather than stable.
    pub built_locally: bool,
}

impl DecidedBlockContext {
    /// Validates a blinded envelope's decision bindings against this context (SIP-94 §6).
    fn validate_blinded(
        &self,
        blinded: &BlindedExecutionPayloadEnvelope,
    ) -> Result<(), SpecificError> {
        let mismatch = |field| SpecificError::EnvelopeBindingMismatch { field };
        if blinded.payload_root != self.payload_root {
            return Err(mismatch("payload_root"));
        }
        if blinded.beacon_block_root != self.beacon_block_root {
            return Err(mismatch("beacon_block_root"));
        }
        if blinded.parent_beacon_block_root != self.parent_block_root {
            return Err(mismatch("parent_beacon_block_root"));
        }
        // An externally built decision has no self-build envelope duty at all; reject the
        // context side before comparing the envelope's copy.
        if self.builder_index != BUILDER_INDEX_SELF_BUILD {
            return Err(mismatch("context_builder_index"));
        }
        if blinded.builder_index != self.builder_index {
            return Err(mismatch("builder_index"));
        }
        if blinded.execution_requests_root != self.execution_requests_root {
            return Err(mismatch("execution_requests_root"));
        }
        Ok(())
    }

    fn blinded_envelope(&self) -> BlindedExecutionPayloadEnvelope {
        BlindedExecutionPayloadEnvelope {
            payload_root: self.payload_root,
            execution_requests_root: self.execution_requests_root,
            builder_index: self.builder_index,
            beacon_block_root: self.beacon_block_root,
            parent_beacon_block_root: self.parent_block_root,
        }
    }

    /// True if `other` carries the same decision bindings, ignoring the operator-local
    /// `built_locally` bit.
    fn same_decision(&self, other: &DecidedBlockContext) -> bool {
        self.payload_root == other.payload_root
            && self.beacon_block_root == other.beacon_block_root
            && self.parent_block_root == other.parent_block_root
            && self.execution_requests_root == other.execution_requests_root
            && self.builder_index == other.builder_index
            && self.block_hash == other.block_hash
    }
}

const MAX_VALIDATORS_PER_OPERATOR: NonZeroUsize =
    NonZeroUsize::new(3000).expect("3000 is non-zero");

const DEFAULT_GAS_LIMIT: u64 = 36_000_000;

const RANDAO_REVEAL_LOG_NAME: &str = "RANDAO reveal";
const BLOCK_LOG_NAME: &str = "block";
const VALIDATOR_REGISTRATION_LOG_NAME: &str = "validator registration";
const AGGREGATE_LOG_NAME: &str = "aggregate";
const SELECTION_PROOF_LOG_NAME: &str = "selection proof";
const SYNC_SELECTION_PROOF_LOG_NAME: &str = "sync selection proof";
const SYNC_COMMITTEE_CONTRIBUTION_LOG_NAME: &str = "sync committee contribution";

/// Upper bound, in slots, on how long `sign_proposer_preferences` waits for a validator's signature
/// to be reconstructed.
const PROPOSER_PREFERENCES_COLLECTION_TIMEOUT_SLOTS: u32 = 2;

/// A busy fee-history writer should not cost a matching block its signing share. Keep the
/// read wait short to leave time for collection and publication within the proposal slot.
const DECIDED_BID_FEE_READ_WAIT: Duration = Duration::from_millis(100);

/// Upper bound, in slots, on how long `sign_request_auth_v1` waits when the proposal slot is in
/// the future. Matches [`PROPOSER_PREFERENCES_COLLECTION_TIMEOUT_SLOTS`] and its rationale: the
/// Lighthouse builder-preferences service awaits each proposer sequentially in a per-slot loop,
/// so an unbounded no-quorum wait would head-of-line-block every later proposer.
const REQUEST_AUTH_COLLECTION_TIMEOUT_SLOTS: u32 = 2;

/// Anchor's direct-call upper bound for `sign_request_auth_v1` when the proposal slot is current.
/// Lighthouse's block service applies a tighter 200 ms outer deadline on cold cache misses, omits
/// an unsignable builder, and continues block production. This one-second backstop still governs
/// direct callers outside that private block-service wrapper.
const REQUEST_AUTH_PROPOSAL_SLOT_TIMEOUT: Duration = Duration::from_secs(1);

/// Whether and how to bound a request-auth signature collection; see
/// `request_auth_collection_bound` for the slot-aware policy.
enum RequestAuthCollectionBound {
    /// Run the collection, capped at the given duration.
    Bounded(Duration),
    /// The proposal slot has already passed: do not start a collection at all.
    DeclinePastSlot,
}

/// Return an expected-wait error before and during the slot from which peers are expected to have
/// emitted (SIP-94 §5): slot `slots_per_epoch / 2 - 1` of the epoch preceding the proposal.
/// Allow that slot for peers to prepare and deliver their shares; normal failure reporting resumes
/// in the following slot.
/// Genesis-epoch proposals have no preceding epoch, and an unavailable clock fails open to
/// normal failure reporting. Return the emission slot with the decision so the error names the
/// same emission window used for suppression.
fn pending_peer_emission(
    now: Option<Slot>,
    proposal_slot: Slot,
    slots_per_epoch: u64,
) -> Option<SpecificError> {
    let proposal_epoch = proposal_slot.epoch(slots_per_epoch);
    if proposal_epoch == Epoch::new(0) {
        return None;
    }
    let peers_expected_from_slot =
        (proposal_epoch - 1).start_slot(slots_per_epoch) + (slots_per_epoch / 2 - 1);
    now.is_some_and(|now| now <= peers_expected_from_slot)
        .then_some(SpecificError::CollectionPendingPeerEmission {
            proposal_slot,
            peers_expected_from_slot,
        })
}

/// A request to collect a committee signature for a single validator.
///
/// The shared fields (`validator`, `signing_root`) drive `collect_prepared_signatures`,
/// while `duty_data` carries duty-specific context needed by the assembly step.
#[derive(Clone)]
struct SigningRequest<T> {
    validator: ValidatorMetadata,
    signing_root: Hash256,
    duty_data: T,
}

/// Fork-normalized result of a committee beacon-vote decision.
///
/// `decided_index` is present only for Gloas votes. Keeping it optional preserves the pre-Gloas
/// contract that the beacon-node-supplied attestation index is not overwritten after consensus.
struct DecidedVote {
    block_root: Hash256,
    source: Checkpoint,
    target: Checkpoint,
    decided_hash: Hash256,
    decided_index: Option<u64>,
}

impl<T> SigningRequest<T> {
    /// Look up this request's collected signature, consuming the request.
    ///
    /// Returns `Ok((duty_data, signature))` on success, or `Err(pubkey)` if
    /// the validator index is missing or no signature was collected.
    ///
    /// Keyed by `(index, root)` rather than index alone because one validator can hold several
    /// distinct roots in a single batch (an `AggregatorCommittee` duty allows one aggregate plus
    /// one contribution per subcommittee).
    fn resolve(self, signatures: &CollectedSignatures) -> Result<(T, Signature), PublicKeyBytes> {
        let sig = self
            .validator
            .index
            .and_then(|idx| signatures.get(&(idx, self.signing_root)).cloned())
            .ok_or(self.validator.public_key)?;
        Ok((self.duty_data, sig))
    }
}

/// Signatures collected for one committee batch, keyed by the request that produced each.
type CollectedSignatures = HashMap<(ValidatorIndex, Hash256), Signature>;

/// Drive signature collection to completion, keeping each result as it resolves.
///
/// Results are taken one at a time rather than as a group so that a root which never reaches
/// quorum withholds only itself; callers surface missing roots through
/// `SigningRequest::resolve` failing for the affected request.
async fn drain_signatures<F, E>(mut pending: FuturesUnordered<F>) -> CollectedSignatures
where
    F: Future<Output = (ValidatorIndex, Hash256, Result<Signature, E>)>,
    E: Debug,
{
    let mut signatures = HashMap::with_capacity(pending.len());
    while let Some((index, signing_root, result)) = pending.next().await {
        match result {
            Ok(signature) => {
                signatures.insert((index, signing_root), signature);
            }
            Err(e) => {
                error!(?index, ?signing_root, error = ?e, "Failed to collect signature");
            }
        }
    }
    signatures
}

/// Handle committee signing errors with consistent timeout/failure metrics.
///
/// On success, returns the signed results. On timeout or failure, logs,
/// increments per-validator metrics, and returns an empty vec.
async fn run_committee_signing<T>(
    committee_id: CommitteeId,
    count: usize,
    counter: &LazyLock<validator_metrics::Result<IntCounterVec>>,
    fut: impl Future<Output = Result<Vec<T>, Error>>,
) -> Result<Vec<T>, Error> {
    match fut.await {
        Ok(signed) => Ok(signed),
        Err(Error::SpecificError(SpecificError::Timeout)) => {
            warn!(?committee_id, "Committee signing timed out");
            for _ in 0..count {
                validator_metrics::inc_counter_vec(counter, &[metrics::TIMEOUT]);
            }
            Ok(Vec::new())
        }
        Err(e) => {
            error!(?committee_id, error = ?e, "Committee signing failed");
            for _ in 0..count {
                validator_metrics::inc_counter_vec(counter, &[metrics::OTHER_ERROR]);
            }
            Ok(Vec::new())
        }
    }
}

fn determine_slot_elapsed_ms(slot_clock: &impl SlotClock) -> Option<u64> {
    slot_clock
        .millis_from_current_slot_start()
        .map(|d| d.as_millis() as u64)
}

pub struct AnchorValidatorStore<
    T: SlotClock + 'static,
    E: EthSpec,
    C: ConsensusDecider<E> = QbftManager<E, T>,
> {
    database: Arc<NetworkDatabase>,
    decrypted_keys: Mutex<LruCache<[u8; ENCRYPTED_KEY_LENGTH], SecretKey>>,
    /// Block-QBFT decision contexts, keyed `(validator, slot)`.
    decided_block_contexts: Mutex<HashMap<DecidedBlockKey, DecidedBlockContext>>,
    signature_collector: Box<dyn SignatureCollecting>,
    consensus: Arc<C>,
    slashing_protection: Arc<SlashingDatabase>,
    slashing_protection_last_prune: Mutex<Epoch>,
    disable_slashing_protection: bool,
    slot_clock: T,
    spec: Arc<ChainSpec>,
    genesis_validators_root: Hash256,
    private_key: Option<Rsa<Private>>,
    fork_schedule: Arc<ForkSchedule>,
    voting_context_tx: watch::Sender<Option<Arc<VotingContext>>>,
    /// Watch channel for `VotingAssignments` (cached at slot start)
    voting_assignments_tx: watch::Sender<Option<Arc<VotingAssignments>>>,
    /// Watch channel for `AggregationAssignments` (cached at the aggregation deadline)
    aggregation_assignments_tx: watch::Sender<Option<Arc<AggregationAssignments<E>>>>,
    gas_limit_overrides: GasLimitOverrides,
    gas_limit_schedule: GasLimitSchedule,
    // MEV configuration is applied at the operator level and applies to all validators this
    // operator controls
    builder_boost_factor: Option<u64>,
    prefer_builder_proposals: bool,
    /// See [`ProposerDelays`] and [`await_proposer_delay`] for the semantics.
    proposer_delays: ProposerDelays,
    /// Quick-round timeout of proposer QBFT instances.
    proposer_round_timeout: Duration,
    strict_mfp: bool,
    is_synced: watch::Receiver<bool>,
    task_executor: TaskExecutor,
    /// `(committee, slot)` keys whose Boole+ `AggregatorCommittee` post-consensus execution has
    /// already been started.
    ///
    /// Registered by the slot pipeline in [`Self::update_aggregation_assignments`] before those
    /// assignments are published, first-insert-only. That registration is the single writer, so
    /// the complete decided worklist is signed and batched exactly once no matter how often the
    /// pipeline runs. The execution handles themselves travel to their sole consumer (the
    /// metadata service's publisher) through the registration's return value; this set only
    /// provides registration idempotence across the retention window.
    aggregator_post_consensus: Mutex<HashSet<(CommitteeId, Slot)>>,
}

/// How far into `slot` the clock currently is, or `None` if the clock cannot answer.
///
/// Measured against the slot *named*, so the result is comparable to a delay target defined against
/// that same slot. [`determine_slot_elapsed_ms`] is not usable here: it is relative to the current
/// slot and wraps modulo the slot duration, so a duty that overran would read as a fresh one and
/// re-arm the delay.
fn elapsed_in_slot(slot_clock: &impl SlotClock, slot: Slot) -> Option<Duration> {
    let start = slot_clock.start_of(slot)?;
    // Both are durations since the UNIX epoch. `None` also covers a clock reporting a time before
    // the slot began, which fails open like any other unreadable clock.
    slot_clock.now_duration()?.checked_sub(start)
}

/// Outcome of evaluating the configured proposer delay for one proposer duty.
///
/// The no-wait cases are kept distinct because they are the operator's diagnostic: "off", "the
/// floor did not bite", and "no clock" otherwise all render as a flat zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProposerDelayDecision {
    Disabled,
    /// Configured, but the target offset had already passed.
    TargetPassed,
    Waited(Duration),
    /// Skipped: the clock could not say how far into the slot we are.
    ClockUnavailable,
}

/// Decides the proposer delay from timings alone, so the policy is testable without a store.
///
/// `elapsed` comes from [`elapsed_in_slot`]; `None` fails open.
fn proposer_delay_decision_at(
    proposer_delay: Duration,
    elapsed: Option<Duration>,
) -> ProposerDelayDecision {
    if proposer_delay.is_zero() {
        return ProposerDelayDecision::Disabled;
    }
    let Some(elapsed) = elapsed else {
        return ProposerDelayDecision::ClockUnavailable;
    };
    match proposer_delay.checked_sub(elapsed) {
        Some(remaining) if !remaining.is_zero() => ProposerDelayDecision::Waited(remaining),
        _ => ProposerDelayDecision::TargetPassed,
    }
}

impl ProposerDelayDecision {
    fn wait(self) -> Option<Duration> {
        match self {
            ProposerDelayDecision::Waited(duration) => Some(duration),
            ProposerDelayDecision::Disabled
            | ProposerDelayDecision::TargetPassed
            | ProposerDelayDecision::ClockUnavailable => None,
        }
    }

    /// Low-cardinality label for metrics and spans.
    fn as_str(self) -> &'static str {
        match self {
            ProposerDelayDecision::Disabled => "disabled",
            ProposerDelayDecision::TargetPassed => "target_passed",
            ProposerDelayDecision::Waited(_) => "waited",
            ProposerDelayDecision::ClockUnavailable => "clock_unavailable",
        }
    }
}

/// The configured proposer delays, one per side of the Gloas (ePBS) fork.
///
/// Each proposer duty uses whichever value matches the Ethereum fork at its slot, selected by
/// [`proposer_delay_at_epoch`]. The values are independent, with no fallback between them, and
/// both default to zero (disabled). This mirrors go-ssv's `ProposerDelay` / `ProposerDelayEPBS`
/// pair: the split exists because ePBS retimes the proposal deadline, so the safe ranges differ.
///
/// Unvalidated by construction; the per-value caps are enforced in `client`'s config parsing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProposerDelays {
    /// Applied to duties in slots before the Gloas fork.
    pub pre_gloas: Duration,
    /// Applied to duties in slots at or after the Gloas fork.
    pub gloas: Duration,
}

/// The operator's gas limit overrides, one per duty. Neither falls back to the other.
///
/// Zero is not an override; `client`'s config parsing maps it to `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GasLimitOverrides {
    /// `--gas-limit`: validator registrations, which stop at the Gloas fork.
    pub registrations: Option<NonZeroU64>,
    /// `--gas-limit-epbs`: Gloas proposer preferences.
    pub proposer_preferences: Option<NonZeroU64>,
}

/// Which configured proposer delay applies to a duty in `epoch`: the ePBS value from the Gloas
/// fork on, the regular value before it. Forks activate on epoch boundaries, so the duty epoch
/// determines the fork at the duty slot exactly; this is go-ssv's `proposerDelayForSlot` keyed by
/// the epoch the `ValidatorStore` seam already receives.
///
/// Also returns the matching low-cardinality source label for the duty span, so an operator can
/// tell "delay off" from "the fork switched values" when the wait reads zero after Gloas.
fn proposer_delay_at_epoch(
    spec: &ChainSpec,
    delays: ProposerDelays,
    epoch: Epoch,
) -> (Duration, &'static str) {
    if spec.fork_name_at_epoch(epoch).gloas_enabled() {
        (delays.gloas, "gloas")
    } else {
        (delays.pre_gloas, "pre_gloas")
    }
}

/// Holds this proposer duty until `proposer_delay` into its slot, recording the outcome either way,
/// including the no-wait cases.
///
/// The delay is a *floor* from the start of the slot, not extra latency: a duty whose RANDAO
/// pre-consensus already ran past it waits no longer. `proposer_delay` is already fork-selected by
/// [`proposer_delay_at_epoch`], so this matches go-ssv's `ProposerDelay` before Gloas and
/// `ProposerDelayEPBS` after it, and the same configured value yields the same request time on
/// either client.
///
/// `elapsed` is passed in rather than re-read so the wait and
/// [`metrics::RANDAO_REVEAL_COMPLETION_OFFSET`] share one measurement; operators are told to
/// compare them. Missing slot timing fails open. When the delay *does* apply it knowingly spends
/// proposal headroom, which is the trade the operator opted into.
async fn await_proposer_delay(proposer_delay: Duration, elapsed: Option<Duration>) {
    let decision = proposer_delay_decision_at(proposer_delay, elapsed);
    let outcome = decision.as_str();

    // Measure the real sleep, not the plan: both readings are documented as the wait applied.
    let waited = match decision.wait() {
        Some(planned) => {
            let started = Instant::now();
            sleep(planned).await;
            started.elapsed()
        }
        None => Duration::ZERO,
    };

    Span::current().record("proposer_delay_outcome", outcome);
    Span::current().record("proposer_delay_waited_ms", waited.as_millis() as u64);
    metrics::observe_timer_vec(&metrics::PROPOSER_DELAY_APPLIED, &[outcome], waited);

    if let ProposerDelayDecision::ClockUnavailable = decision {
        warn!(
            checkpoint = instrumentation::checkpoints::PROPOSER_DELAY_APPLIED,
            outcome,
            "Slot timing unreadable (clock unavailable or reported time before slot start), \
             skipping configured proposer delay"
        );
    } else {
        trace!(
            checkpoint = instrumentation::checkpoints::PROPOSER_DELAY_APPLIED,
            outcome,
            waited_ms = waited.as_millis() as u64,
            "Proposer delay evaluated"
        );
    }
}

impl<T: SlotClock, E: EthSpec, C: ConsensusDecider<E> + 'static> AnchorValidatorStore<T, E, C> {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        database: Arc<NetworkDatabase>,
        signature_collector: Box<dyn SignatureCollecting>,
        consensus: Arc<C>,
        slashing_protection: Arc<SlashingDatabase>,
        disable_slashing_protection: bool,
        slot_clock: T,
        spec: Arc<ChainSpec>,
        genesis_validators_root: Hash256,
        private_key: Option<Rsa<Private>>,
        fork_schedule: Arc<ForkSchedule>,
        gas_limit_overrides: GasLimitOverrides,
        gas_limit_schedule: GasLimitSchedule,
        builder_boost_factor: Option<u64>,
        prefer_builder_proposals: bool,
        proposer_delays: ProposerDelays,
        proposer_round_timeout: Duration,
        strict_mfp: bool,
        is_synced: watch::Receiver<bool>,
        task_executor: TaskExecutor,
    ) -> Arc<AnchorValidatorStore<T, E, C>> {
        Arc::new(Self {
            database,
            decrypted_keys: Mutex::new(LruCache::new(MAX_VALIDATORS_PER_OPERATOR)),
            decided_block_contexts: Mutex::new(HashMap::new()),
            signature_collector,
            consensus,
            slashing_protection,
            slashing_protection_last_prune: Mutex::new(Epoch::new(0)),
            disable_slashing_protection,
            slot_clock,
            spec,
            genesis_validators_root,
            private_key,
            fork_schedule,
            voting_context_tx: watch::channel(None).0,
            voting_assignments_tx: watch::channel(None).0,
            aggregation_assignments_tx: watch::channel(None).0,
            gas_limit_overrides,
            gas_limit_schedule,
            builder_boost_factor,
            prefer_builder_proposals,
            proposer_delays,
            proposer_round_timeout,
            strict_mfp,
            is_synced,
            task_executor,
            aggregator_post_consensus: Mutex::new(HashSet::new()),
        })
    }

    fn proposer_preference_gas_limit(&self, epoch: Epoch) -> u64 {
        self.gas_limit_overrides
            .proposer_preferences
            .map(NonZeroU64::get)
            .or_else(|| self.gas_limit_schedule.gas_limit_for_epoch(epoch))
            .unwrap_or(DEFAULT_GAS_LIMIT)
    }

    /// Report the effective preference target for the first relevant proposal epoch at startup.
    pub fn log_proposer_preference_gas_limit(&self, proposal_epoch: Epoch) {
        let scheduled_gas_limit = self.gas_limit_schedule.gas_limit_for_epoch(proposal_epoch);
        let configured_gas_limit = self.gas_limit_overrides.proposer_preferences;
        let source = if configured_gas_limit.is_some() {
            "operator_override"
        } else if scheduled_gas_limit.is_some() {
            "ssv_schedule"
        } else {
            "fallback"
        };
        info!(
            %proposal_epoch,
            target_gas_limit = self.proposer_preference_gas_limit(proposal_epoch),
            source,
            configured_gas_limit = configured_gas_limit.map(NonZeroU64::get),
            scheduled_gas_limit,
            schedule_entries = self.gas_limit_schedule.as_vec().len(),
            "Proposer preference gas limit"
        );
    }

    fn proposer_preference_fee_cutoff(&self, epoch: Epoch) -> Option<u64> {
        let cutoff_slot = epoch
            .saturating_sub(self.spec.min_seed_lookahead)
            .start_slot(E::slots_per_epoch());
        Some(self.slot_clock.start_of(cutoff_slot)?.as_secs())
    }

    fn proposer_preference_fee_recipient(&self, owner: Address, epoch: Epoch) -> Option<Address> {
        let cutoff = self.proposer_preference_fee_cutoff(epoch)?;
        Self::fee_recipient_at(&self.database, owner, cutoff)
    }

    fn fee_recipient_at(
        database: &NetworkDatabase,
        owner: Address,
        cutoff: u64,
    ) -> Option<Address> {
        match database.fee_recipient_at(owner, cutoff) {
            Ok(fee_recipient) => fee_recipient,
            Err(error) => {
                warn!(%owner, cutoff, %error, "Could not read proposer preference fee recipient");
                None
            }
        }
    }

    async fn decided_fee_recipient(&self, owner: Address, slot: Slot) -> Option<Address> {
        let cutoff = self.proposer_preference_fee_cutoff(slot.epoch(E::slots_per_epoch()))?;
        // If the clock cannot supply a remaining slot budget, still permit an immediate read.
        let now = Instant::now();
        let slot_end = self
            .get_instant_in_slot(slot, self.spec.get_slot_duration())
            .unwrap_or(now);
        let deadline = slot_end.min(now + DECIDED_BID_FEE_READ_WAIT);
        match self
            .database
            .fee_recipient_at_until(owner, cutoff, deadline)
            .await
        {
            Ok(fee_recipient) => fee_recipient,
            Err(error) => {
                warn!(%owner, cutoff, %error, "Could not read decided bid fee recipient");
                None
            }
        }
    }

    fn get_validator_and_cluster(
        &self,
        validator_pubkey: PublicKeyBytes,
    ) -> Result<(ValidatorMetadata, Cluster), Error> {
        let state = self.database.state();
        let validator = state
            .metadata()
            .get_by(&validator_pubkey)
            .ok_or(Error::UnknownPubkey(validator_pubkey))?
            .clone();

        // First, attempt to get the cluster normally
        if let Some(cluster) = state.clusters().get_by(&validator.cluster_id) {
            if cluster.liquidated {
                return Err(Error::SpecificError(SpecificError::ClusterLiquidated));
            }
            return Ok((validator, cluster.clone()));
        }

        // If cluster is missing, this indicates a database inconsistency
        // Log the error with context
        error!(
            validator_pubkey = %validator_pubkey,
            cluster_id = ?validator.cluster_id,
            "Database inconsistency detected: validator references non-existent cluster"
        );

        // Return specific error with context for potential recovery
        Err(Error::SpecificError(
            SpecificError::ValidatorClusterMismatch {
                validator_pubkey,
                cluster_id: validator.cluster_id,
            },
        ))
    }

    fn get_domain(&self, epoch: Epoch, domain: Domain) -> Hash256 {
        self.spec.get_domain(
            epoch,
            domain,
            &self.spec.fork_at_epoch(epoch),
            self.genesis_validators_root,
        )
    }

    /// Get the set of validator indices for validators we have shares for in a committee.
    ///
    /// This is used to filter decided consensus data to only validators we can sign for.
    fn get_committee_validator_indices(
        &self,
        committee_id: &CommitteeId,
    ) -> HashSet<ValidatorIndex> {
        let state = self.database.state();
        state
            .metadata()
            .get_all_by(committee_id)
            .filter_map(|v| v.index)
            .collect()
    }

    /// Group items by SSV committee, looking up each item's cluster.
    ///
    /// Items with unknown pubkeys or cluster lookup failures are logged and skipped.
    fn group_by_committee<I>(
        &self,
        items: Vec<I>,
        get_pubkey: impl Fn(&I) -> PublicKeyBytes,
    ) -> HashMap<CommitteeId, (Cluster, Vec<(ValidatorMetadata, I)>)> {
        let mut mapping: HashMap<CommitteeId, (Cluster, Vec<(ValidatorMetadata, I)>)> =
            HashMap::new();
        for item in items {
            let pubkey = get_pubkey(&item);
            match self.get_validator_and_cluster(pubkey) {
                Ok((validator, cluster)) => {
                    let committee_id = cluster.committee_id();
                    let (_, validators) = mapping
                        .entry(committee_id)
                        .or_insert_with(|| (cluster, Vec::new()));
                    validators.push((validator, item));
                }
                Err(Error::UnknownPubkey(pk)) => {
                    warn!(?pk, "Unknown pubkey while grouping, skipping");
                }
                Err(e) => {
                    error!(error = ?e, ?pubkey, "Failed to get cluster, skipping");
                }
            }
        }
        mapping
    }

    /// Collect committee signatures for a batch of signing requests.
    ///
    /// Shared across all `sign_committee_*` methods. It builds `CollectionMode::Committee`,
    /// runs `collect_signature` concurrently for each validator, and returns the signatures.
    /// The `validator_partial_signature_batch_size` parameter is the number of validator partial
    /// signatures this operator puts into one outgoing committee message. It is not the threshold
    /// for reconstructing a signature from other operators' shares.
    async fn collect_prepared_signatures<D>(
        &self,
        role: Role,
        slot: Slot,
        cluster: &Cluster,
        validator_partial_signature_batch_size: usize,
        data_hash: Hash256,
        prepared: &[SigningRequest<D>],
    ) -> Result<CollectedSignatures, Error> {
        let collection_mode = CollectionMode::Committee {
            validator_partial_signature_batch_size,
            base_hash: data_hash,
        };

        let pending: FuturesUnordered<_> = prepared
            .iter()
            .filter_map(|item| {
                let index = item.validator.index?;
                let collection_mode = collection_mode.clone();
                Some(async move {
                    let result = self
                        .collect_signature(
                            PartialSignatureKind::PostConsensus,
                            role,
                            collection_mode,
                            &item.validator,
                            cluster,
                            item.signing_root,
                            slot,
                        )
                        .await;
                    (index, item.signing_root, result)
                })
            })
            .collect();

        Ok(drain_signatures(pending).await)
    }

    /// Run `AggregatorCommittee` QBFT consensus at the fork-specific aggregation deadline.
    ///
    /// Called once per `(committee, slot)` by the post-consensus execution in
    /// [`crate::aggregator_post_consensus`], which supplies the value this operator proposes.
    pub(crate) async fn run_aggregator_committee_consensus(
        &self,
        committee_id: CommitteeId,
        slot: Slot,
        cluster: &Cluster,
        our_consensus_data: &AggregatorCommitteeConsensusData<E>,
    ) -> Result<AggregatorCommitteeConsensusData<E>, Error> {
        let timer =
            metrics::start_timer_vec(&metrics::CONSENSUS_TIMES, &[metrics::AGGREGATOR_COMMITTEE]);
        let timeout_mode = TimeoutMode::SlotTime {
            round_deadline_origin: self
                .get_instant_in_slot(slot, self.spec.get_aggregate_attestation_due::<E>(slot))?,
        };

        let completed = self
            .consensus
            .decide_instance(
                AggregatorCommitteeInstanceId {
                    committee: committee_id,
                    instance_height: slot.as_usize().into(),
                },
                our_consensus_data.clone(),
                Box::new(AggregatorCommitteeDataValidator::new()),
                timeout_mode,
                &cluster.cluster_members,
            )
            .await
            .map_err(SpecificError::from)?;
        drop(timer);

        match completed {
            Completed::TimedOut => Err(Error::SpecificError(SpecificError::Timeout)),
            Completed::Success(data) => Ok(data),
        }
    }

    /// Compute the signing root for a sync committee selection proof.
    ///
    /// Each subnet has a different signing root based on `SyncAggregatorSelectionData{Slot,
    /// SubcommitteeIndex}`.
    pub fn compute_sync_selection_root(&self, slot: Slot, subnet_id: u64) -> Hash256 {
        let epoch = slot.epoch(E::slots_per_epoch());
        let domain = self.get_domain(epoch, Domain::SyncCommitteeSelectionProof);
        SyncAggregatorSelectionData {
            slot,
            subcommittee_index: subnet_id,
        }
        .signing_root(domain)
    }

    fn sync_selection_proof_descriptor(
        &self,
        slot: Slot,
        callback_subnet: SyncSubnetId,
        position_counts: &HashMap<SyncSubnetId, usize>,
    ) -> Result<Vec<SyncCommitteeBatchEntry>, SyncSelectionProofAssignmentError> {
        if position_counts.is_empty() {
            return Err(SyncSelectionProofAssignmentError::Empty);
        }
        if !position_counts.contains_key(&callback_subnet) {
            return Err(SyncSelectionProofAssignmentError::MissingCallbackSubnet {
                subnet_id: callback_subnet,
            });
        }

        let subnet_count = E::SyncCommitteeSubnetCount::to_u64();
        if let Some(subnet_id) = position_counts
            .keys()
            .copied()
            .filter(|subnet_id| u64::from(*subnet_id) >= subnet_count)
            .min_by_key(|subnet_id| u64::from(*subnet_id))
        {
            return Err(SyncSelectionProofAssignmentError::OutOfRangeSubnet {
                subnet_id,
                subnet_count,
            });
        }

        // Total the whole assignment before enforcing the cap. Accumulating while constructing the
        // descriptor would report a partial sum that depends on `HashMap` iteration order.
        let expanded_positions = position_counts
            .values()
            .copied()
            .fold(0usize, usize::saturating_add);
        if expanded_positions > MAX_SYNC_COMMITTEE_POSITIONS {
            return Err(SyncSelectionProofAssignmentError::TooManyPositions {
                count: expanded_positions,
                max: MAX_SYNC_COMMITTEE_POSITIONS,
            });
        }

        let mut descriptor = Vec::with_capacity(position_counts.len());
        for (&subnet_id, &position_count) in position_counts {
            descriptor.push(SyncCommitteeBatchEntry {
                subnet_id,
                signing_root: self.compute_sync_selection_root(slot, subnet_id.into()),
                multiplicity: position_count,
            });
        }

        // Numeric subnet order makes retries byte-identical. Since
        // `subnet = position / subcommittee_size` is monotonic, ascending duty positions produce
        // the same root order, and repeated positions within one subnet share a root. Receiver
        // correctness remains multiset-based and does not depend on this order.
        descriptor.sort_unstable_by_key(|entry| u64::from(entry.subnet_id));
        Ok(descriptor)
    }

    #[expect(clippy::too_many_arguments)]
    async fn collect_signature(
        &self,
        signature_kind: PartialSignatureKind,
        role: Role,
        collection_mode: CollectionMode,
        validator: &ValidatorMetadata,
        cluster: &Cluster,
        signing_root: Hash256,
        slot: Slot,
    ) -> Result<Signature, Error> {
        let metadata = self.signature_metadata(signature_kind, role, cluster, slot)?;
        let requester = match collection_mode {
            CollectionMode::SingleValidator => SignatureRequester::SingleValidator {
                pubkey: validator.public_key,
            },
            CollectionMode::SingleValidatorBatch {
                subnet_id,
                descriptor,
            } => SignatureRequester::SingleValidatorBatch {
                pubkey: validator.public_key,
                subnet_id,
                descriptor,
            },
            CollectionMode::Committee {
                validator_partial_signature_batch_size,
                base_hash,
            } => SignatureRequester::Committee {
                validator_partial_signature_batch_size,
                base_hash,
            },
        };
        let signing_data = self.validator_signing_data(validator, signing_root)?;

        let _timer =
            validator_metrics::start_timer_vec(&validator_metrics::SIGNING_TIMES, &["ssv"]);

        let collector =
            self.signature_collector
                .sign_and_collect(metadata, requester, signing_data);
        Ok((*collector.await.map_err(SpecificError::from)?).clone())
    }

    fn signature_metadata(
        &self,
        kind: PartialSignatureKind,
        role: Role,
        cluster: &Cluster,
        slot: Slot,
    ) -> Result<SignatureMetadata, Error> {
        Ok(SignatureMetadata {
            kind,
            role,
            threshold: cluster
                .get_f()
                .safe_mul(2)
                .and_then(|x| x.safe_add(1))
                .map_err(SpecificError::from)?,
            slot,
            committee_id: cluster.committee_id(),
        })
    }

    fn validator_signing_data(
        &self,
        validator: &ValidatorMetadata,
        root: Hash256,
    ) -> Result<ValidatorSigningData, Error> {
        let encrypted_private_key = self
            .database
            .state()
            .shares()
            .get_by(&validator.public_key)
            .ok_or(Error::UnknownPubkey(validator.public_key))?
            .encrypted_private_key;
        let share = if let Some(operator_key) = &self.private_key {
            Some(
                self.decrypted_keys
                    .lock()
                    .try_get_or_insert(encrypted_private_key, || {
                        decrypt_key_share(operator_key, encrypted_private_key, validator.public_key)
                            .map_err(|_| SpecificError::KeyShareDecryptionFailed)
                    })
                    .cloned()?,
            )
        } else {
            None
        };
        Ok(ValidatorSigningData {
            root,
            index: validator.index.ok_or(SpecificError::MissingIndex)?,
            validator_pubkey: validator.public_key,
            share,
        })
    }

    /// Bound a [`Self::collect_signature`] future, mapping elapse to `CollectionTimeout` (the
    /// collector itself never emits it). A zero `bound` fails fast without polling `collect`,
    /// so no collection starts and no partial signature is broadcast.
    async fn collect_within(
        bound: Duration,
        collect: impl Future<Output = Result<Signature, Error>>,
    ) -> Result<Signature, Error> {
        let timed_out = || {
            Error::SpecificError(SpecificError::SignatureCollectionFailed(
                CollectionError::CollectionTimeout,
            ))
        };
        if bound.is_zero() {
            return Err(timed_out());
        }
        match tokio::time::timeout(bound, collect).await {
            Ok(result) => result,
            Err(_elapsed) => Err(timed_out()),
        }
    }

    async fn decide_abstract_block(
        &self,
        validator: &ValidatorMetadata,
        cluster: &Cluster,
        signable_block: &BeaconBlock<E, BlindedPayload<E>>,
        local_payload_root: Option<Hash256>,
    ) -> Result<UnsignedBlock<E>, Error> {
        let block = signable_block.as_block();
        let slot = block.slot();

        // first, we have to get to consensus
        let timer = metrics::start_timer_vec(&metrics::CONSENSUS_TIMES, &[metrics::BLOCK]);
        let timeout_mode = TimeoutMode::Relative {
            current_round_start_time: self.get_instant_in_slot(slot, Duration::ZERO)?,
            round_timeout: self.proposer_round_timeout,
        };

        // Define the proposer instance identity for QBFT consensus
        let instance_id = ProposerInstanceId {
            validator: validator.public_key,
            duty: ValidatorDutyKind::Proposal,
            instance_height: slot.as_usize().into(),
        };

        // Get the validator index, ensuring it exists
        let validator_index = validator.index.ok_or(SpecificError::MissingIndex)?;

        // Determine the appropriate version based on block type
        let block_version = block.fork_name_unchecked().into();

        // Create the validator duty information
        let validator_duty = ValidatorDuty {
            r#type: BEACON_ROLE_PROPOSER,
            pub_key: validator.public_key,
            slot,
            validator_index,
            committee_index: 0,
            committee_length: 0,
            committees_at_slot: 0,
            validator_committee_index: 0,
            validator_sync_committee_indices: Default::default(),
        };

        let proposal_bytes = if let BeaconBlockRef::Gloas(gloas) = block {
            let bid = &gloas.body.signed_execution_payload_bid.message;
            validate_bid_fee_recipient(bid.builder_index, bid.fee_recipient, || {
                self.proposer_preference_fee_recipient(cluster.owner, block.epoch())
            })
            .map_err(SpecificError::BidFeeRecipient)?;
            let payload_root = match local_payload_root {
                Some(root) => root,
                None if bid.builder_index == BUILDER_INDEX_SELF_BUILD => {
                    return Err(Error::SpecificError(SpecificError::MissingLocalPayloadRoot));
                }
                None => Hash256::ZERO,
            };
            let proposal = GloasProposalData {
                block: gloas.clone().into(),
                payload_root,
            };
            proposal
                .validate_payload_root()
                .map_err(SpecificError::InvalidQbftData)?;
            proposal.as_ssz_bytes()
        } else {
            signable_block.as_ssz_bytes()
        };

        let consensus_data = ProposerConsensusData {
            duty: validator_duty,
            version: block_version,
            data_ssz: try_to_variable_list(proposal_bytes, |provided, max| {
                Error::SpecificError(SpecificError::DataTooLarge(format!(
                    "Block data too large for consensus: {} > {}",
                    provided, max
                )))
            })?,
        };

        let data_validator = self.create_proposer_consensus_data_validator(
            validator.public_key,
            cluster.owner,
            slot,
        );

        // Initiate QBFT consensus for this block proposal
        let completed = self
            .consensus
            .decide_instance(
                instance_id,
                consensus_data,
                data_validator,
                timeout_mode,
                &cluster.cluster_members,
            )
            .await
            .map_err(SpecificError::from)?;
        drop(timer);

        let completed_data = match completed {
            Completed::TimedOut => return Err(Error::SpecificError(SpecificError::Timeout)),
            Completed::Success(data) => data,
        };

        // Decode the decided data into a block we can sign
        let (unsigned_block, payload_root) = decode_decided_block(&completed_data)
            .map_err(|err| Error::SpecificError(SpecificError::InvalidQbftData(err)))?;

        // Record the decided context for later reads. This point is reached holding the consensus
        // decided value and each operator's own local proposal. Every participating
        // operator records the same context. Post-Gloas only.
        if let Some(payload_root) = payload_root
            && let UnsignedBlock::Full(FullBlockContents::Block(decided_block)) = &unsigned_block
            && let Ok(bid) = decided_block.body().signed_execution_payload_bid()
        {
            // Coverage may have changed during QBFT, and the winning bid can differ from ours.
            let builder_index = bid.message().builder_index();
            if builder_index != BUILDER_INDEX_SELF_BUILD {
                let expected = self.decided_fee_recipient(cluster.owner, slot).await;
                validate_bid_fee_recipient(builder_index, bid.message().fee_recipient(), || {
                    expected
                })
                .map_err(SpecificError::BidFeeRecipient)?;
            }
            let decided_root = decided_block.canonical_root();
            let context = DecidedBlockContext {
                payload_root,
                beacon_block_root: decided_root,
                // The block's own parent_root, per SIP-94 §6 (the bid carries an equal copy,
                // enforced by process_execution_payload_bid, but the block is the source).
                parent_block_root: decided_block.parent_root(),
                execution_requests_root: bid.message().execution_requests_root(),
                builder_index,
                block_hash: bid.message().block_hash(),
                built_locally: block.tree_hash_root() == decided_root,
            };
            self.record_decided_block_context(validator.public_key, slot, context)
                .map_err(Error::SpecificError)?;
        }

        Ok(unsigned_block)
    }

    /// Record the block-QBFT decision context for `(validator_pubkey, slot)`.
    ///
    /// First-write-wins. A repeat write of the same context is idempotent. A write of a different
    /// context is a hard error that keeps the first.
    ///
    /// Entries older than `MAX_DECIDED_ROOT_AGE_SLOTS` relative to the inserted slot are dropped
    /// on insert. A write for an old slot cannot evict a newer entry. This eviction mechanism only
    /// restricts the map from storing old contexts.
    fn record_decided_block_context(
        &self,
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
        context: DecidedBlockContext,
    ) -> Result<(), SpecificError> {
        let key = DecidedBlockKey {
            validator: validator_pubkey,
            slot,
        };

        let mut decided_block_contexts = self.decided_block_contexts.lock();

        // Addition on the stored side, so an early slot cannot underflow.
        decided_block_contexts
            .retain(|stored_key, _| stored_key.slot + MAX_DECIDED_ROOT_AGE_SLOTS >= slot);

        match decided_block_contexts.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(context);
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().same_decision(&context) {
                    // `built_locally` is excluded from conflict identity and merged with
                    // OR: a repeat invocation can recompute it against a different local
                    // candidate while the decision itself is unchanged.
                    entry.get_mut().built_locally |= context.built_locally;
                    Ok(())
                } else {
                    Err(SpecificError::DecidedRootConflict(Box::new(
                        DecidedRootConflict {
                            validator_pubkey,
                            slot,
                            existing_root: entry.get().beacon_block_root,
                            new_root: context.beacon_block_root,
                        },
                    )))
                }
            }
        }
    }

    /// Read the block-QBFT decision context for `(validator_pubkey, slot)`.
    ///
    /// The current slot comes from `self.slot_clock`, never from the caller, so untrusted input
    /// cannot bypass the staleness check.
    ///
    /// The staleness check runs before the lookup. Eviction alone cannot reject a stale entry:
    /// with no later insert, an old entry stays in the map.
    ///
    /// Reads are non-destructive and return the context by value.
    fn get_decided_block_context(
        &self,
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
    ) -> Result<DecidedBlockContext, Error> {
        let current_slot = self.slot_clock.now().ok_or(SpecificError::SlotClock)?;

        if slot + MAX_DECIDED_ROOT_AGE_SLOTS < current_slot {
            return Err(Error::SpecificError(SpecificError::DecidedRootStale {
                validator_pubkey,
                slot,
                current_slot,
            }));
        }

        self.decided_block_contexts
            .lock()
            .get(&DecidedBlockKey {
                validator: validator_pubkey,
                slot,
            })
            .copied()
            .ok_or(Error::SpecificError(
                SpecificError::DecidedRootUnavailable {
                    validator_pubkey,
                    slot,
                },
            ))
    }

    /// The configured payload-due deadline for `slot` (SIP-94 §6). At or after it the envelope
    /// cannot satisfy the slot, so signature collection may not start or continue.
    fn envelope_deadline(&self, slot: Slot) -> Result<Instant, Error> {
        let deadline = self.get_instant_in_slot(slot, self.spec.get_payload_due())?;
        if Instant::now() >= deadline {
            return Err(Error::SpecificError(
                SpecificError::EnvelopeDeadlinePassed { slot },
            ));
        }
        Ok(deadline)
    }

    async fn sign_abstract_block(
        &self,
        validator: &ValidatorMetadata,
        cluster: &Cluster,
        signable_block: impl SignableBlock<E>,
        current_slot: Slot,
    ) -> Result<SignedBlock<E>, Error> {
        debug!(signable_block = ?signable_block.as_block().block_header(), "Decided on BeaconBlock to sign");

        let block = signable_block.as_block();

        // Make sure the block slot is not higher than the current slot to avoid potential attacks.
        if block.slot() > current_slot {
            warn!(
                block_slot = block.slot().as_u64(),
                current_slot = current_slot.as_u64(),
                "Not signing block with slot greater than current slot",
            );
            return Err(Error::GreaterThanCurrentSlot {
                slot: block.slot(),
                current_slot,
            });
        }

        let domain_hash = self.get_domain(block.epoch(), Domain::BeaconProposer);

        let header = block.block_header();

        if !self.disable_slashing_protection {
            convert_slashing_result(self.slashing_protection.check_and_insert_block_proposal(
                &validator.public_key,
                &header,
                domain_hash,
            ))?;
        }

        let signing_root = block.signing_root(domain_hash);
        let signature = if block.fork_name_unchecked() >= ForkName::Gloas {
            let context = self.get_decided_block_context(validator.public_key, header.slot)?;
            let metadata = self.signature_metadata(
                PartialSignatureKind::PostConsensus,
                Role::Proposer,
                cluster,
                header.slot,
            )?;
            let block_data = self.validator_signing_data(validator, signing_root)?;
            let envelope_data = if context.builder_index == BUILDER_INDEX_SELF_BUILD {
                let domain = self.get_domain(block.epoch(), Domain::BeaconBuilder);
                Some(self.validator_signing_data(
                    validator,
                    context.blinded_envelope().signing_root(domain),
                )?)
            } else {
                None
            };
            (*self
                .signature_collector
                .sign_proposer_packet(metadata, validator.public_key, block_data, envelope_data)
                .await
                .map_err(SpecificError::from)?)
            .clone()
        } else {
            self.collect_signature(
                PartialSignatureKind::PostConsensus,
                Role::Proposer,
                CollectionMode::SingleValidator,
                validator,
                cluster,
                signing_root,
                header.slot,
            )
            .await?
        };
        Ok(signable_block.to_signed_block(signature))
    }

    /// Get the [`VotingContext`] for the given [`Slot`], waiting for it to become available if
    /// necessary. If the requested slot has already passed, an error is returned.
    ///
    /// IMPORTANT: The voting context is computed starting at 1/3rd into the slot - so do not try
    /// to retrieve it if sleeping until then is not tolerable.
    async fn get_voting_context(&self, slot: Slot) -> Result<Arc<VotingContext>, Error> {
        let Some(metadata) = self
            .voting_context_tx
            .subscribe()
            .wait_for(|m| {
                m.as_ref()
                    .is_some_and(|metadata| metadata.voting_assignments.slot >= slot)
            })
            .await
            .ok()
            .and_then(|metadata| metadata.clone())
        else {
            error!(%slot, "Unexpected error while waiting for metadata");
            return Err(Error::SpecificError(SpecificError::Metadata));
        };

        if metadata.voting_assignments.slot == slot {
            Ok(metadata)
        } else {
            error!(
                %slot,
                published_slot = %metadata.voting_assignments.slot,
                "Got newer metadata - performance issues?"
            );
            Err(Error::SpecificError(SpecificError::Metadata))
        }
    }

    fn update_voting_context(&self, metadata: VotingContext) {
        self.voting_context_tx
            .send_replace(Some(Arc::new(metadata)));
    }

    /// Get validator voting assignments, waiting if not yet available for this slot.
    ///
    /// This method waits until `VotingAssignments` for the requested slot becomes available.
    /// Returns an error if the requested slot has already passed or if the watch channel is closed.
    pub async fn get_voting_assignments(
        &self,
        slot: Slot,
    ) -> Result<Arc<VotingAssignments>, Error> {
        let Some(voting_assignments) = self
            .voting_assignments_tx
            .subscribe()
            .wait_for(|d| d.as_ref().is_some_and(|info| info.slot >= slot))
            .await
            .ok()
            .and_then(|info| info.clone())
        else {
            return Err(Error::SpecificError(SpecificError::MetadataChannelClosed));
        };

        if voting_assignments.slot == slot {
            Ok(voting_assignments)
        } else {
            Err(Error::SpecificError(SpecificError::MetadataSlotPassed))
        }
    }

    /// Update validator voting assignments (called by `MetadataService` at slot start).
    ///
    /// This publishes the `VotingAssignments` to all subscribers via the watch channel.
    pub fn update_voting_assignments(&self, voting_assignments: VotingAssignments) {
        self.voting_assignments_tx
            .send_replace(Some(Arc::new(voting_assignments)));
    }

    /// Get aggregator voting assignments, waiting if not yet available for this slot.
    ///
    /// This method waits until `AggregationAssignments` for the requested slot becomes available.
    /// Consumed by aggregation duties at the fork-specific aggregation deadline.
    ///
    /// Returns an error if the requested slot has already passed or if the watch channel is closed.
    pub async fn get_aggregation_assignments(
        &self,
        slot: Slot,
    ) -> Result<Arc<AggregationAssignments<E>>, Error> {
        let Some(aggregator_info) = self
            .aggregation_assignments_tx
            .subscribe()
            .wait_for(|a| a.as_ref().is_some_and(|info| info.slot >= slot))
            .await
            .ok()
            .and_then(|info| info.clone())
        else {
            return Err(Error::SpecificError(
                SpecificError::AggregatorInfoChannelClosed,
            ));
        };

        if aggregator_info.slot == slot {
            Ok(aggregator_info)
        } else {
            Err(Error::SpecificError(
                SpecificError::AggregatorInfoSlotPassed,
            ))
        }
    }

    /// Update aggregator voting assignments at the fork-specific aggregation deadline.
    ///
    /// This publishes the `AggregationAssignments` to all subscribers via the watch channel.
    /// Once selection proofs have been computed by Lighthouse,
    /// `DutyAndProof.selection_proof.is_some()` accurately indicates `is_aggregator`.
    ///
    /// It also starts each Boole+ committee's post-consensus signing execution, before publishing,
    /// so that every consumer able to observe these assignments can also observe the execution they
    /// belong to. See [`crate::aggregator_post_consensus`].
    ///
    /// Returns the executions newly registered by this call, for the caller to hand to the
    /// aggregate publisher. Only vacant insertions are returned, so repeated calls for one slot
    /// cannot register a second publisher for the same `(committee, slot)`.
    #[must_use = "dropping the returned executions disables Boole+ aggregate publication"]
    pub(crate) fn update_aggregation_assignments(
        self: &Arc<Self>,
        info: AggregationAssignments<E>,
    ) -> Vec<(CommitteeId, AggregatorPostConsensusShared<E>)> {
        let new_executions = self.start_aggregator_post_consensus(&info);
        self.aggregation_assignments_tx
            .send_replace(Some(Arc::new(info)));
        new_executions
    }

    /// Return [`SpecificError::Timeout`] if the given future does not complete at `delay` into the
    /// given slot.
    ///
    /// In the unlikely case the `slot_clock` errors, we time out after `delay`.
    async fn timeout_within_slot<O>(
        &self,
        slot: Slot,
        delay: Duration,
        future: impl Future<Output = Result<O, impl Into<Error>>>,
    ) -> Result<O, Error> {
        let timeout_time = self
            .slot_clock
            .start_of(slot)
            .and_then(|start| {
                self.slot_clock
                    .now_duration()
                    .map(|now| (start + delay).saturating_sub(now))
            })
            .unwrap_or(delay);

        select! {
            result = future => {
                result.map_err(Into::into)
            },
            _ = sleep(timeout_time) => {
                Err(SpecificError::Timeout.into())
            }
        }
    }

    fn get_instant_in_slot(&self, slot: Slot, delay: Duration) -> Result<Instant, Error> {
        // We can calculate an instant only by adding a duration to the current instant.

        // First, we get the duration since unix epoch to the target time.
        let target_duration = self
            .slot_clock
            .start_of(slot)
            .map(|start| start + delay)
            .ok_or(SpecificError::SlotClock)?;
        // Then, we get the current time as duration since unix epoch.
        let now_duration = self
            .slot_clock
            .now_duration()
            .ok_or(SpecificError::SlotClock)?;
        // We calculate the difference and add or substract it depending on whether the target is
        // before or after the current time.
        let difference = target_duration.abs_diff(now_duration);
        let instant = if target_duration > now_duration {
            Instant::now() + difference
        } else {
            Instant::now() - difference
        };
        Ok(instant)
    }

    pub async fn collect_voluntary_exit_partial_signatures(
        &self,
        validator_pubkey: PublicKeyBytes,
        voluntary_exit: VoluntaryExit,
        slot: Slot,
    ) -> Result<SignedVoluntaryExit, Error> {
        let spec = self.spec.clone();
        let domain_hash = voluntary_exit.get_domain(self.genesis_validators_root, &spec);
        let signing_root = voluntary_exit.signing_root(domain_hash);
        let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;

        let signature = self
            .collect_signature(
                PartialSignatureKind::VoluntaryExit,
                Role::VoluntaryExit,
                CollectionMode::SingleValidator,
                &validator,
                &cluster,
                signing_root,
                slot,
            )
            .await?;

        // Create signed exit message
        let signed_exit = SignedVoluntaryExit {
            message: voluntary_exit,
            signature,
        };

        Ok(signed_exit)
    }

    /// LH's payload attestation service only crit-logs whatever error we return, so emit
    /// operator-grade telemetry before surfacing collection failures.
    fn report_ptc_collection_failure(
        &self,
        error: &Error,
        validator_pubkey: &PublicKeyBytes,
        slot: Slot,
    ) {
        match instrumentation::classify_collection_failure(error) {
            CollectionFailureClass::NoSignature => {
                warn!(
                    ?validator_pubkey,
                    %slot,
                    ?error,
                    "Insufficient partial signatures for payload attestation"
                );
                metrics::inc_counter_vec(
                    &metrics::PTC_RECONSTRUCTION_FAILURES,
                    &[metrics::PTC_FAILURE_NO_SIGNATURE],
                );
            }
            CollectionFailureClass::Infra => {
                error!(
                    ?validator_pubkey,
                    %slot,
                    ?error,
                    "Signature collection infrastructure failure for payload attestation"
                );
                metrics::inc_counter_vec(
                    &metrics::PTC_RECONSTRUCTION_FAILURES,
                    &[metrics::PTC_FAILURE_INFRA],
                );
            }
            CollectionFailureClass::NonCollection => {
                error!(
                    ?validator_pubkey,
                    %slot,
                    ?error,
                    "Failed to sign payload attestation"
                );
            }
        }
    }

    /// Report a ProposerPreferences collection failure, or return its expected-wait status.
    fn report_proposer_preferences_collection_failure(
        &self,
        error: Error,
        preferences: &ProposerPreferences,
        signing_root: Hash256,
    ) -> Error {
        if matches!(
            error,
            Error::SpecificError(SpecificError::SignatureCollectionFailed(
                CollectionError::CollectionTimeout
            ))
        ) && let Some(pending) = pending_peer_emission(
            self.slot_clock.now(),
            preferences.proposal_slot,
            E::slots_per_epoch(),
        ) {
            return pending.into();
        }
        match instrumentation::classify_collection_failure(&error) {
            CollectionFailureClass::NoSignature => {
                warn!(
                    validator_index = preferences.validator_index,
                    proposal_slot = %preferences.proposal_slot,
                    target_gas_limit = preferences.target_gas_limit,
                    dependent_root = ?preferences.dependent_root,
                    ?signing_root,
                    ?error,
                    "Insufficient partial signatures to reconstruct ProposerPreferences; possible \
                     causes: too few operators reached the threshold, partial-signature delivery \
                     loss, or operators diverged on the signing root (target_gas_limit or \
                     dependent_root)"
                );
                metrics::inc_counter_vec(
                    &metrics::PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES,
                    &[metrics::PROPOSER_PREFERENCES_FAILURE_INSUFFICIENT_PARTIAL_SIGNATURES],
                );
            }
            CollectionFailureClass::Infra => {
                error!(
                    validator_index = preferences.validator_index,
                    proposal_slot = %preferences.proposal_slot,
                    ?error,
                    "ProposerPreferences signature collection infrastructure failure"
                );
                metrics::inc_counter_vec(
                    &metrics::PROPOSER_PREFERENCES_RECONSTRUCTION_FAILURES,
                    &[metrics::PROPOSER_PREFERENCES_FAILURE_INFRA],
                );
            }
            CollectionFailureClass::NonCollection => {
                error!(
                    validator_index = preferences.validator_index,
                    proposal_slot = %preferences.proposal_slot,
                    ?error,
                    "Failed to sign ProposerPreferences"
                );
            }
        }
        error
    }

    /// Slot-aware bound for a request-auth signature collection.
    ///
    /// - Future proposal slot (cache-warming via the builder-preferences service): allow
    ///   [`REQUEST_AUTH_COLLECTION_TIMEOUT_SLOTS`] for peers to sign as their own per-slot loops
    ///   reach the same proposer.
    /// - Current slot: bound direct calls within [`REQUEST_AUTH_PROPOSAL_SLOT_TIMEOUT`]. The
    ///   Lighthouse block service applies a tighter 200 ms outer deadline on a cold cache miss so
    ///   block production can continue without that builder.
    /// - Past slot: decline, so the collection future is never constructed and no partial signature
    ///   is broadcast. The selected Lighthouse builder-preferences service skips elapsed duties,
    ///   but this remains a defensive contract for other callers. Declines are expected behavior
    ///   and are kept out of the failure reporter so they cannot pollute the divergence metric.
    fn request_auth_collection_bound(
        &self,
        proposal_slot: Slot,
    ) -> Result<RequestAuthCollectionBound, Error> {
        let current_slot = self.slot_clock.now().ok_or(SpecificError::SlotClock)?;
        Ok(if proposal_slot > current_slot {
            RequestAuthCollectionBound::Bounded(
                self.spec.get_slot_duration() * REQUEST_AUTH_COLLECTION_TIMEOUT_SLOTS,
            )
        } else if proposal_slot == current_slot {
            RequestAuthCollectionBound::Bounded(REQUEST_AUTH_PROPOSAL_SLOT_TIMEOUT)
        } else {
            RequestAuthCollectionBound::DeclinePastSlot
        })
    }

    /// Report a RequestAuth collection failure, or return its expected-wait status.
    ///
    /// `request_auth.data` is opaque builder authentication material agreed out of band; it is
    /// logged only by length, never raw.
    fn report_request_auth_collection_failure(
        &self,
        error: Error,
        validator_pubkey: &PublicKeyBytes,
        request_auth: &RequestAuth,
        signing_root: Hash256,
    ) -> Error {
        if matches!(
            error,
            Error::SpecificError(SpecificError::SignatureCollectionFailed(
                CollectionError::CollectionTimeout
            ))
        ) && let Some(pending) = pending_peer_emission(
            self.slot_clock.now(),
            request_auth.slot,
            E::slots_per_epoch(),
        ) {
            return pending.into();
        }
        match instrumentation::classify_collection_failure(&error) {
            CollectionFailureClass::NoSignature => {
                warn!(
                    ?validator_pubkey,
                    proposal_slot = %request_auth.slot,
                    auth_data_len = request_auth.data.len(),
                    ?signing_root,
                    ?error,
                    "Insufficient partial signatures to reconstruct SignedRequestAuth; possible \
                     causes: too few operators reached the threshold, partial-signature delivery \
                     loss, or operators diverged on the builder auth data"
                );
                metrics::inc_counter_vec(
                    &metrics::REQUEST_AUTH_RECONSTRUCTION_FAILURES,
                    &[metrics::REQUEST_AUTH_FAILURE_INSUFFICIENT_PARTIAL_SIGNATURES],
                );
            }
            CollectionFailureClass::Infra => {
                error!(
                    ?validator_pubkey,
                    proposal_slot = %request_auth.slot,
                    ?error,
                    "RequestAuth signature collection infrastructure failure"
                );
                metrics::inc_counter_vec(
                    &metrics::REQUEST_AUTH_RECONSTRUCTION_FAILURES,
                    &[metrics::REQUEST_AUTH_FAILURE_INFRA],
                );
            }
            CollectionFailureClass::NonCollection => {
                error!(
                    ?validator_pubkey,
                    proposal_slot = %request_auth.slot,
                    ?error,
                    "Failed to sign RequestAuth"
                );
            }
        }
        error
    }

    fn create_proposer_consensus_data_validator(
        &self,
        validator_pubkey: PublicKeyBytes,
        owner: Address,
        slot: Slot,
    ) -> Box<ProposerConsensusDataValidator<E>> {
        let database = Arc::clone(&self.database);
        let cutoff = self.proposer_preference_fee_cutoff(slot.epoch(E::slots_per_epoch()));
        Box::new(ProposerConsensusDataValidator::new(
            Arc::clone(&self.slashing_protection),
            self.disable_slashing_protection,
            self.spec.clone(),
            validator_pubkey,
            self.genesis_validators_root,
            move || Self::fee_recipient_at(&database, owner, cutoff?),
        ))
    }

    fn create_beacon_vote_validator(
        &self,
        slot: Slot,
        validator_attestation_committees: HashMap<PublicKeyBytes, u64>,
    ) -> Box<BeaconVoteValidator<E>> {
        let slashing_protection =
            (!self.disable_slashing_protection).then(|| Arc::clone(&self.slashing_protection));

        Box::new(BeaconVoteValidator::new(
            slot,
            slashing_protection,
            self.spec.clone(),
            validator_attestation_committees,
            self.genesis_validators_root,
            self.strict_mfp,
        ))
    }

    /// Constructs the QBFT data validator for Gloas-era committee attestation duties. The
    /// context's same-slot head root is captured here, once per instance.
    fn create_gloas_beacon_vote_validator(
        &self,
        slot: Slot,
        voting_context: &VotingContext,
        validator_attestation_committees: HashMap<PublicKeyBytes, u64>,
    ) -> Box<GloasBeaconVoteValidator<E>> {
        let slashing_protection =
            (!self.disable_slashing_protection).then(|| Arc::clone(&self.slashing_protection));

        Box::new(GloasBeaconVoteValidator::new(
            slot,
            voting_context.same_slot_head_root,
            slashing_protection,
            self.spec.clone(),
            validator_attestation_committees,
            self.genesis_validators_root,
            self.strict_mfp,
        ))
    }

    fn get_attesting_validators_in_committee(
        &self,
        metadata: &VotingContext,
        committee_id: CommitteeId,
    ) -> HashMap<PublicKeyBytes, u64> {
        let committee_validators = self
            .database
            .state()
            .metadata()
            .get_all_by(&committee_id)
            .map(|v| v.public_key)
            .collect::<HashSet<_>>();

        metadata
            .voting_assignments
            .attesting_committees
            .iter()
            .filter_map(|(&pubkey, &index)| {
                committee_validators
                    .contains(&pubkey)
                    .then_some((pubkey, index))
            })
            .collect::<HashMap<_, _>>()
    }

    /// Sign a single aggregate and proof (pre-Boole per-validator path).
    async fn sign_single_aggregate_and_proof(
        self: &Arc<Self>,
        aggregate: AggregateToSign<E>,
    ) -> Result<SignedAggregateAndProof<E>, Error> {
        let future = async {
            let signing_epoch = aggregate.aggregate.data().target.epoch;
            let (validator, cluster) = self.get_validator_and_cluster(aggregate.pubkey)?;

            let version = DataVersion::for_attestation_shape(&aggregate.aggregate);

            let message = AggregateAndProof::from_attestation(
                aggregate.aggregator_index,
                aggregate.aggregate,
                aggregate.selection_proof,
            );

            let timer = metrics::start_timer_vec(
                &metrics::CONSENSUS_TIMES,
                &[metrics::AGGREGATE_AND_PROOF],
            );
            let timeout_mode = TimeoutMode::SlotTime {
                round_deadline_origin: self.get_instant_in_slot(
                    message.aggregate().data().slot,
                    self.spec
                        .get_aggregate_attestation_due::<E>(message.aggregate().data().slot),
                )?,
            };

            let completed = self
                .consensus
                .decide_instance(
                    ProposerInstanceId {
                        validator: aggregate.pubkey,
                        duty: ValidatorDutyKind::Aggregator,
                        instance_height: message.aggregate().data().slot.as_usize().into(),
                    },
                    ProposerConsensusData {
                        duty: ValidatorDuty {
                            r#type: BEACON_ROLE_AGGREGATOR,
                            pub_key: aggregate.pubkey,
                            slot: message.aggregate().data().slot,
                            validator_index: validator.index.ok_or(SpecificError::MissingIndex)?,
                            committee_index: message.aggregate().data().index,
                            // TODO: it seems the below are not needed (anymore?)
                            // potentially related: https://github.com/sigp/anchor/issues/263
                            committee_length: 0,
                            committees_at_slot: 0,
                            validator_committee_index: 0,
                            validator_sync_committee_indices: Default::default(),
                        },
                        version,
                        data_ssz: try_to_variable_list(message.as_ssz_bytes(), |provided, max| {
                            Error::SpecificError(SpecificError::DataTooLarge(format!(
                                "Attestation data too large for consensus: {} > {}",
                                provided, max
                            )))
                        })?,
                    },
                    self.create_proposer_consensus_data_validator(
                        aggregate.pubkey,
                        cluster.owner,
                        message.aggregate().data().slot,
                    ),
                    timeout_mode,
                    &cluster.cluster_members,
                )
                .await
                .map_err(SpecificError::from)?;
            drop(timer);

            let data = match completed {
                Completed::TimedOut => {
                    return Err(Error::SpecificError(SpecificError::Timeout));
                }
                Completed::Success(data) => data,
            };

            let message: AggregateAndProof<E> = data
                .version
                .decode_aggregate_and_proof(&data.data_ssz)
                .map_err(|e| Error::SpecificError(e.into()))?;

            debug!(
                aggregator_index = ?message.aggregator_index(),
                data = ?message.aggregate().data(),
                num_set_aggregation_bits = message.aggregate().num_set_aggregation_bits(),
                "Decided on AggregateAndProof to sign"
            );

            let domain_hash = self.get_domain(signing_epoch, Domain::AggregateAndProof);
            let signing_root = message.signing_root(domain_hash);
            let signature = self
                .collect_signature(
                    PartialSignatureKind::PostConsensus,
                    Role::Aggregator,
                    CollectionMode::SingleValidator,
                    &validator,
                    &cluster,
                    signing_root,
                    message.aggregate().get_slot(),
                )
                .await?;

            Ok(SignedAggregateAndProof::from_aggregate_and_proof(
                message, signature,
            ))
        };
        run_and_update_metrics(
            AGGREGATE_LOG_NAME,
            &validator_metrics::SIGNED_AGGREGATES_TOTAL,
            future,
        )
        .await
    }

    /// Sign a single sync committee contribution (pre-Boole per-validator path).
    async fn sign_single_sync_committee_contribution(
        self: &Arc<Self>,
        contribution: ContributionToSign<E>,
    ) -> Result<SignedContributionAndProof<E>, Error> {
        let future = async {
            let slot = contribution.contribution.slot;
            let epoch = slot.epoch(E::slots_per_epoch());
            let aggregator_index = contribution.aggregator_index;
            let aggregator_pubkey = contribution.aggregator_pubkey;
            let subcommittee_index = contribution.contribution.subcommittee_index;
            let (validator, cluster) = self.get_validator_and_cluster(aggregator_pubkey)?;

            let signing_data = ContributionAndProofSigningData {
                contribution: contribution.contribution,
                selection_proof: contribution.selection_proof,
            };

            // Get aggregator voting assignments from Phase 3 at the aggregation deadline
            let aggregator_info = self.get_aggregation_assignments(slot).await?;

            let signing_data = match aggregator_info
                .multi_sync_aggregators
                .get(&aggregator_pubkey)
            {
                None => vec![signing_data],
                Some(contribution_waiter) => {
                    let mut data = contribution_waiter.submit_and_wait(signing_data).await;
                    data.sort_by(|a, b| {
                        a.contribution
                            .subcommittee_index
                            .cmp(&b.contribution.subcommittee_index)
                    });
                    data
                }
            };

            let data = Contributions::new(
                signing_data
                    .iter()
                    .map(|signing_data| {
                        // Wrap contribution to match Go-SSV's encoding
                        ContributionWrapper::from(Contribution {
                            selection_proof_sig: signing_data.selection_proof.clone().into(),
                            contribution: signing_data.contribution.clone(),
                        })
                    })
                    .collect(),
            )
            .map_err(|_| SpecificError::TooManySyncSubnetsToSign)?;

            let timer = metrics::start_timer_vec(
                &metrics::CONSENSUS_TIMES,
                &[metrics::SYNC_CONTRIBUTION_AND_PROOF],
            );
            let timeout_mode = TimeoutMode::SlotTime {
                round_deadline_origin: self
                    .get_instant_in_slot(slot, self.spec.get_contribution_message_due::<E>(slot))?,
            };

            let completed = self
                .consensus
                .decide_instance(
                    ProposerInstanceId {
                        validator: aggregator_pubkey,
                        duty: ValidatorDutyKind::SyncCommitteeAggregator,
                        instance_height: slot.as_usize().into(),
                    },
                    ProposerConsensusData {
                        duty: ValidatorDuty {
                            r#type: BEACON_ROLE_SYNC_COMMITTEE_CONTRIBUTION,
                            pub_key: aggregator_pubkey,
                            slot,
                            validator_index: validator.index.ok_or(SpecificError::MissingIndex)?,
                            committee_index: 0,
                            committee_length: 0,
                            committees_at_slot: 0,
                            validator_committee_index: aggregator_index,
                            validator_sync_committee_indices: Default::default(),
                        },
                        version: ForkName::Altair.into(),
                        data_ssz: try_to_variable_list(data.as_ssz_bytes(), |provided, max| {
                            Error::SpecificError(SpecificError::DataTooLarge(format!(
                                "Sync committee data too large for consensus: {} > {}",
                                provided, max
                            )))
                        })?,
                    },
                    self.create_proposer_consensus_data_validator(
                        aggregator_pubkey,
                        cluster.owner,
                        slot,
                    ),
                    timeout_mode,
                    &cluster.cluster_members,
                )
                .await;
            drop(timer);

            let data = match completed {
                Ok(Completed::Success(data)) => data,
                Ok(Completed::TimedOut) => return Err(SpecificError::Timeout.into()),
                Err(err) => return Err(SpecificError::QbftError(err).into()),
            };

            let data = Contributions::<E>::from_ssz_bytes(&data.data_ssz)
                .map_err(|e| Error::from(SpecificError::InvalidQbftData(e)))?;

            let domain_hash = self.get_domain(epoch, Domain::ContributionAndProof);
            let PreparedSyncContributionBatch {
                callback_message: message,
                callback_signing_root: signing_root,
                descriptor,
            } = prepare_decided_sync_contributions(
                data,
                SyncSubnetId::new(subcommittee_index),
                aggregator_index,
                domain_hash,
            )?;

            debug!(
                slot = %message.contribution.slot,
                block_root = ?message.contribution.beacon_block_root,
                subcommittee_index = message.contribution.subcommittee_index,
                num_set_aggregation_bits = message.contribution.aggregation_bits.num_set_bits(),
                "Decided on Contribution to sign"
            );

            let collection_mode =
                sync_committee_collection_mode(SyncSubnetId::new(subcommittee_index), descriptor);
            self.collect_signature(
                PartialSignatureKind::PostConsensus,
                Role::SyncCommittee,
                collection_mode,
                &validator,
                &cluster,
                signing_root,
                slot,
            )
            .await
            .map(|signature| SignedContributionAndProof { message, signature })
        };
        run_and_update_metrics(
            SYNC_COMMITTEE_CONTRIBUTION_LOG_NAME,
            &validator_metrics::SIGNED_SYNC_COMMITTEE_CONTRIBUTIONS_TOTAL,
            future,
        )
        .await
    }

    /// Whether Lighthouse's callbacks own publication of aggregator-committee duties at `epoch`.
    ///
    /// Pre-Boole they do; from Boole the metadata service's publisher owns both classes
    /// (aggregates and sync contributions) and the callbacks return empty batches. This is the
    /// exact complement of the publisher's registration gate (consensus data is only built for
    /// Boole+ slots), so exactly one path publishes for any duty. Both callbacks derive `epoch`
    /// from the duty's own payload (the aggregate's target epoch, the contribution's slot),
    /// which equal the duty slot's epoch by construction.
    pub(crate) fn lighthouse_owns_publication(&self, epoch: Epoch) -> bool {
        self.fork_schedule.active_fork(epoch) < Fork::Boole
    }

    /// Run the shared committee beacon-vote consensus with fork-correct data and timing.
    ///
    /// Attestation and sync-message callers for the same `(committee, slot)` attach to one typed
    /// QBFT instance. The first initialization owns the timeout configuration, so constructing the
    /// instance ID and round-deadline origin here prevents the two callers from drifting
    /// independently.
    async fn decide_committee_vote(
        &self,
        committee_id: CommitteeId,
        slot: Slot,
        voting_context: &VotingContext,
        validator_attestation_committees: HashMap<PublicKeyBytes, u64>,
        cluster_members: &IndexSet<OperatorId>,
    ) -> Result<DecidedVote, Error> {
        let timer = metrics::start_timer_vec(&metrics::CONSENSUS_TIMES, &[metrics::BEACON_VOTE]);
        let timeout_mode = TimeoutMode::SlotTime {
            round_deadline_origin: self
                .get_instant_in_slot(slot, self.spec.get_attestation_due::<E>(slot))?,
        };
        let instance_id = CommitteeInstanceId {
            committee: committee_id,
            instance_height: slot.as_usize().into(),
        };

        let result = match voting_context.vote.clone() {
            SlotVote::Gloas(seed) => {
                let completed = self
                    .consensus
                    .decide_instance(
                        instance_id,
                        seed,
                        self.create_gloas_beacon_vote_validator(
                            slot,
                            voting_context,
                            validator_attestation_committees,
                        ),
                        timeout_mode,
                        cluster_members,
                    )
                    .await
                    .map_err(SpecificError::from)?;

                match completed {
                    Completed::TimedOut => Err(Error::SpecificError(SpecificError::Timeout)),
                    Completed::Success(decided) => Ok(SlotVote::Gloas(decided)),
                }
            }
            SlotVote::Base(seed) => {
                let completed = self
                    .consensus
                    .decide_instance(
                        instance_id,
                        seed,
                        self.create_beacon_vote_validator(slot, validator_attestation_committees),
                        timeout_mode,
                        cluster_members,
                    )
                    .await
                    .map_err(SpecificError::from)?;

                match completed {
                    Completed::TimedOut => Err(Error::SpecificError(SpecificError::Timeout)),
                    Completed::Success(decided) => Ok(SlotVote::Base(decided)),
                }
            }
        };
        drop(timer);
        let decided_vote = result?;
        voting_context.remember_decided_vote(committee_id, decided_vote.clone())?;
        Ok(DecidedVote {
            block_root: decided_vote.block_root(),
            source: decided_vote.source(),
            target: decided_vote.target(),
            decided_hash: decided_vote.qbft_hash(),
            decided_index: decided_vote.decided_index(),
        })
    }

    /// Sign sync committee messages for all validators in a single SSV committee.
    ///
    /// Runs QBFT consensus once for the committee, then collects signatures for each validator.
    async fn sign_committee_sync_committee_signatures(
        &self,
        committee_id: CommitteeId,
        cluster: Cluster,
        messages: Vec<(ValidatorMetadata, SyncMessageToSign)>,
    ) -> Result<Vec<SyncCommitteeMessage>, Error> {
        let Some((_, first)) = messages.first() else {
            warn!("sign_committee_sync_committee_signatures called with empty messages");
            return Ok(vec![]);
        };
        let slot = first.slot;
        let duty_block_root = first.beacon_block_root;
        let epoch = slot.epoch(E::slots_per_epoch());

        let voting_context = self.get_voting_context(slot).await?;
        let validator_attestation_committees =
            self.get_attesting_validators_in_committee(&voting_context, committee_id);

        // Decide over the fork-matching QBFT type so this call attaches to the SAME shared
        // instance the attestation path creates (instances are keyed by `D` via `D::get_map`).
        // Both paths pass the same `voting_context.vote`, so the initial-value hashes match by
        // construction and the second caller joins through `on_completed` instead of spawning a
        // sibling. The helper also makes the shared instance timing structural.
        let decided = self
            .decide_committee_vote(
                committee_id,
                slot,
                &voting_context,
                validator_attestation_committees,
                &cluster.cluster_members,
            )
            .await?;

        // The duty carries the head this node's beacon node reported; the cluster signs the
        // decided root, which can be a different head.
        if decided.block_root == duty_block_root {
            debug!(
                %slot,
                ?committee_id,
                decided_block_root = ?decided.block_root,
                "Decided on sync committee message block root to sign"
            );
        } else {
            info!(
                %slot,
                ?committee_id,
                decided_block_root = ?decided.block_root,
                ?duty_block_root,
                "Decided block root differs from sync committee duty, signing decided root"
            );
        }

        // Prepare all validators (metadata already resolved by `group_by_committee`)
        let domain = self.get_domain(epoch, Domain::SyncCommittee);
        let signing_root = decided.block_root.signing_root(domain);

        let prepared: Vec<SigningRequest<u64>> = messages
            .into_iter()
            .map(|(validator, msg)| SigningRequest {
                validator,
                signing_root,
                duty_data: msg.validator_index,
            })
            .collect();

        // Collect signatures and assemble results
        let committee_validator_indices = self.get_committee_validator_indices(&committee_id);
        let validator_partial_signature_batch_size = voting_context
            .voting_assignments
            .voting_message_count_for_committee(|idx| committee_validator_indices.contains(idx));

        let signatures = self
            .collect_prepared_signatures(
                Role::Committee,
                slot,
                &cluster,
                validator_partial_signature_batch_size,
                decided.decided_hash,
                &prepared,
            )
            .await?;

        let mut results = Vec::with_capacity(prepared.len());
        for req in prepared {
            let (validator_index, signature) = match req.resolve(&signatures) {
                Ok(resolved) => resolved,
                Err(pubkey) => {
                    warn!(
                        ?pubkey,
                        "Missing validator index or signature, skipping sync committee message"
                    );
                    validator_metrics::inc_counter_vec(
                        &validator_metrics::SIGNED_SYNC_COMMITTEE_MESSAGES_TOTAL,
                        &[metrics::OTHER_ERROR],
                    );
                    continue;
                }
            };

            validator_metrics::inc_counter_vec(
                &validator_metrics::SIGNED_SYNC_COMMITTEE_MESSAGES_TOTAL,
                &[validator_metrics::SUCCESS],
            );
            results.push(SyncCommitteeMessage {
                slot,
                beacon_block_root: decided.block_root,
                validator_index,
                signature,
            });
        }

        Ok(results)
    }

    /// Sign attestations for all validators in a single SSV committee.
    ///
    /// Runs QBFT consensus once for the committee, then collects signatures for each validator.
    async fn sign_committee_attestations(
        &self,
        committee_id: CommitteeId,
        cluster: Cluster,
        attestations: Vec<(ValidatorMetadata, AttestationToSign)>,
    ) -> Result<Vec<(SingleAttestation, PublicKeyBytes)>, Error> {
        // Early return and log error for empty attestations
        let Some((_, first_attestation)) = attestations.first() else {
            warn!("sign_committee_attestations called with empty attestations");
            return Ok(vec![]);
        };
        let slot = first_attestation.data.slot;
        let duty_block_root = first_attestation.data.beacon_block_root;

        let voting_context_tx = self.get_voting_context(slot).await?;
        let validator_attestation_committees =
            self.get_attesting_validators_in_committee(&voting_context_tx, committee_id);

        // The duty's identity fields are echoed verbatim into the returned `SingleAttestation`
        // and are not part of the signing root, so a divergence cannot produce an unsafe
        // signature, and the beacon node validates the fields authoritatively at publication.
        // Surface divergences anyway: the same slot-start snapshot feeds the preliminary
        // slashing checks and the exact collector batch size, so a divergence means drifted
        // inputs, not just a doomed publish. Attester mismatches warn because validator
        // indices are permanent once assigned; committee drift is expected under a mid-slot
        // dependent-root change and stays informational.
        for (validator, att) in &attestations {
            let expected_attester = validator.index.map(|idx| *idx as u64);
            let expected_committee = validator_attestation_committees.get(&att.pubkey).copied();
            let reason = if expected_attester != Some(att.attester_index) {
                metrics::IDENTITY_MISMATCH_ATTESTER_INDEX
            } else if expected_committee.is_none() {
                metrics::IDENTITY_MISMATCH_MISSING_FROM_SNAPSHOT
            } else if expected_committee != Some(att.committee_index) {
                metrics::IDENTITY_MISMATCH_COMMITTEE_INDEX
            } else {
                continue;
            };
            metrics::inc_counter_vec(&metrics::ATTESTATION_DUTY_IDENTITY_MISMATCHES, &[reason]);
            if reason == metrics::IDENTITY_MISMATCH_ATTESTER_INDEX {
                warn!(
                    pubkey = ?att.pubkey,
                    attester_index = att.attester_index,
                    ?expected_attester,
                    committee_index = att.committee_index,
                    ?expected_committee,
                    reason,
                    "Attestation duty identity differs from Anchor metadata, publishing anyway"
                );
            } else {
                info!(
                    pubkey = ?att.pubkey,
                    committee_index = att.committee_index,
                    ?expected_committee,
                    reason,
                    "Attestation duty identity differs from Anchor metadata, publishing anyway"
                );
            }
        }

        let decided = self
            .decide_committee_vote(
                committee_id,
                slot,
                &voting_context_tx,
                validator_attestation_committees,
                &cluster.cluster_members,
            )
            .await?;

        // The duty carries the head this node's beacon node reported; the cluster signs the
        // decided root, which can be a different head.
        if decided.block_root == duty_block_root {
            debug!(
                %slot,
                ?committee_id,
                decided_block_root = ?decided.block_root,
                "Decided on attestation block root to sign"
            );
        } else {
            info!(
                %slot,
                ?committee_id,
                decided_block_root = ?decided.block_root,
                ?duty_block_root,
                "Decided block root differs from attestation duty, signing decided root"
            );
        }

        // Shared values for all validators in this committee
        let domain_hash = self.get_domain(decided.target.epoch, Domain::BeaconAttester);

        // Prepare all validators and apply consensus results upfront
        // (metadata already resolved by `group_by_committee`)
        let prepared: Vec<SigningRequest<AttestationToSign>> = attestations
            .into_iter()
            .map(|(validator, mut att)| {
                // Apply consensus result to this attestation
                att.data.beacon_block_root = decided.block_root;
                att.data.source = decided.source;
                att.data.target = decided.target;
                // Gloas: all operators sign over the single cluster-decided attestation index so
                // signing roots match cluster-wide. Pre-Gloas (`None`) leaves the
                // BN-supplied index untouched (`committee_index` pre-Electra, `0` at Electra+).
                if let Some(index) = decided.decided_index {
                    att.data.index = index;
                }

                let signing_root = att.data.signing_root(domain_hash);
                SigningRequest {
                    validator,
                    signing_root,
                    duty_data: att,
                }
            })
            .collect();

        // Collect signatures and assemble results
        let committee_validator_indices = self.get_committee_validator_indices(&committee_id);
        let validator_partial_signature_batch_size = voting_context_tx
            .voting_assignments
            .voting_message_count_for_committee(|idx| committee_validator_indices.contains(idx));

        let signatures = self
            .collect_prepared_signatures(
                Role::Committee,
                slot,
                &cluster,
                validator_partial_signature_batch_size,
                decided.decided_hash,
                &prepared,
            )
            .await?;

        let mut results = Vec::with_capacity(prepared.len());
        for req in prepared {
            let (att, signature) = match req.resolve(&signatures) {
                Ok(resolved) => resolved,
                Err(pubkey) => {
                    warn!(
                        ?pubkey,
                        "Missing validator index or signature, skipping attestation"
                    );
                    continue;
                }
            };

            results.push((
                SingleAttestation {
                    committee_index: att.committee_index,
                    attester_index: att.attester_index,
                    data: att.data,
                    // A single-entry aggregate carrying the reconstructed threshold signature.
                    signature: AggregateSignature::from(&signature),
                },
                att.pubkey,
            ));
        }

        Ok(results)
    }

    /// Provide slashing protection for attestations, safely updating the slashing protection DB.
    ///
    /// Every attestation's data is recorded (when slashing protection is enabled), so the
    /// slashing DB reflects locally emitted partial signatures. Returns the attestations that
    /// passed slashing protection; the rest are dropped with warning logs.
    fn slashing_protection_attestations(
        &self,
        attestations: Vec<(SingleAttestation, PublicKeyBytes)>,
    ) -> Result<Vec<SingleAttestation>, Error> {
        let mut safe_attestations = Vec::with_capacity(attestations.len());
        let mut attestations_to_check = Vec::with_capacity(attestations.len());

        for (attestation, pubkey) in &attestations {
            let domain_hash =
                self.get_domain(attestation.data.target.epoch, Domain::BeaconAttester);
            attestations_to_check.push((
                &attestation.data,
                pubkey,
                domain_hash,
                if self.disable_slashing_protection {
                    CheckSlashability::No
                } else {
                    CheckSlashability::Yes
                },
            ))
        }

        // Batch check the attestations against the slashing protection DB while preserving the
        // order so we can zip the results against the original vec.
        //
        // If the DB transaction fails then we consider the entire batch slashable and discard it.
        let results: Vec<Result<(), Error>> = self
            .slashing_protection
            .check_and_insert_attestations(&attestations_to_check)
            .map_err(Error::Slashable)?
            .into_iter()
            .map(convert_slashing_result)
            .collect();

        for ((attestation, pubkey), slashing_status) in attestations.into_iter().zip(results) {
            match slashing_status {
                Ok(()) => {
                    safe_attestations.push(attestation);
                    validator_metrics::inc_counter_vec(
                        &validator_metrics::SIGNED_ATTESTATIONS_TOTAL,
                        &[validator_metrics::SUCCESS],
                    );
                }
                Err(Error::SameData) => {
                    warn!("Skipping previously signed attestation");
                    validator_metrics::inc_counter_vec(
                        &validator_metrics::SIGNED_ATTESTATIONS_TOTAL,
                        &[validator_metrics::SAME_DATA],
                    );
                }
                Err(Error::Slashable(NotSafe::UnregisteredValidator(pk))) => {
                    error!(
                        ?pk,
                        "Internal error: validator was not properly registered for slashing protection",
                    );
                    validator_metrics::inc_counter_vec(
                        &validator_metrics::SIGNED_ATTESTATIONS_TOTAL,
                        &[validator_metrics::UNREGISTERED],
                    );
                }
                Err(Error::Slashable(err)) => {
                    error!(?err, "Not signing slashable attestation");
                    validator_metrics::inc_counter_vec(
                        &validator_metrics::SIGNED_ATTESTATIONS_TOTAL,
                        &[validator_metrics::SLASHABLE],
                    );
                }
                Err(e) => {
                    error!(
                        error = ?e,
                        public_key = ?pubkey,
                        "Unexpected error during slashing protection check"
                    );
                    validator_metrics::inc_counter_vec(
                        &validator_metrics::SIGNED_ATTESTATIONS_TOTAL,
                        &[metrics::OTHER_ERROR],
                    );
                }
            }
        }

        Ok(safe_attestations)
    }
}

/// Helper function to decode a decided block from consensus data that includes fork-specific
/// decoding logic.
fn decode_decided_block<E: EthSpec>(
    completed_data: &ProposerConsensusData,
) -> Result<(UnsignedBlock<E>, Option<Hash256>), DecodeError> {
    // Gloas carries the block and payload commitment in one decided wrapper.
    // Pre-Gloas: try blinded first, fall back to full block contents.
    if ForkName::from(completed_data.version) >= ForkName::Gloas {
        completed_data.decode_gloas_proposal().map(|proposal| {
            (
                UnsignedBlock::Full(FullBlockContents::Block(BeaconBlock::Gloas(proposal.block))),
                Some(proposal.payload_root),
            )
        })
    } else {
        completed_data
            .decode_blinded_block()
            .map(UnsignedBlock::Blinded)
            .or_else(|_| {
                completed_data
                    .decode_block_contents()
                    .map(UnsignedBlock::Full)
            })
            .map(|block| (block, None))
    }
}

#[cfg(test)]
mod decode_decided_block_tests {
    use ssv_types::{
        ValidatorIndex,
        consensus::{
            BEACON_ROLE_PROPOSER, DataVersion, GloasProposalData, ProposerConsensusData,
            ValidatorDuty,
        },
    };
    use ssz_types::VariableList;
    use types::{
        BeaconBlockDeneb, BeaconBlockGloas, BlindedPayload, ChainSpec, EmptyBlock, MainnetEthSpec,
    };

    use super::*;

    fn test_duty() -> ValidatorDuty {
        ValidatorDuty {
            r#type: BEACON_ROLE_PROPOSER,
            pub_key: PublicKeyBytes::empty(),
            slot: Slot::new(1),
            validator_index: ValidatorIndex(0),
            committee_index: 0,
            committee_length: 0,
            committees_at_slot: 0,
            validator_committee_index: 0,
            validator_sync_committee_indices: Default::default(),
        }
    }

    #[test]
    fn gloas_full_block_and_payload_root_decode_together() {
        for (builder_index, payload_root) in [
            (BUILDER_INDEX_SELF_BUILD, Hash256::repeat_byte(0x42)),
            (7, Hash256::ZERO),
        ] {
            // Arrange: self-build and external wrappers both retain their payload field.
            let spec = ChainSpec::mainnet();
            let mut gloas_block = BeaconBlockGloas::<MainnetEthSpec>::empty(&spec);
            gloas_block
                .body
                .signed_execution_payload_bid
                .message
                .builder_index = builder_index;
            let block = BeaconBlock::Gloas(gloas_block.clone());
            let blinded: BeaconBlock<MainnetEthSpec, BlindedPayload<MainnetEthSpec>> =
                block.to_ref().into();
            assert_eq!(
                block.as_ssz_bytes(),
                blinded.as_ssz_bytes(),
                "Gloas full and blinded projections must be byte-identical"
            );
            let data = ProposerConsensusData {
                duty: test_duty(),
                version: DataVersion::from(ForkName::Gloas),
                data_ssz: VariableList::new(
                    GloasProposalData {
                        block: gloas_block,
                        payload_root,
                    }
                    .as_ssz_bytes(),
                )
                .unwrap(),
            };

            // Act: decode the decided wrapper once, retaining both components.
            let decoded = decode_decided_block::<MainnetEthSpec>(&data);

            // Assert: the full block and its actual payload root are returned together.
            match decoded {
                Ok((
                    UnsignedBlock::Full(FullBlockContents::Block(decoded_block)),
                    decoded_root,
                )) => {
                    assert_eq!(decoded_block, block);
                    assert_eq!(decoded_root, Some(payload_root));
                }
                other => panic!("Expected a full Gloas block and payload root, got {other:?}"),
            }
        }
    }

    #[test]
    fn gloas_invalid_bytes_rejected() {
        let data = ProposerConsensusData {
            duty: test_duty(),
            version: DataVersion::from(ForkName::Gloas),
            data_ssz: VariableList::new(vec![0xDE, 0xAD, 0xBE, 0xEF]).unwrap(),
        };

        assert!(decode_decided_block::<MainnetEthSpec>(&data).is_err());
    }

    #[test]
    fn pre_gloas_blinded_block_decodes_directly() {
        let spec = ChainSpec::mainnet();
        let full_block = BeaconBlock::Deneb(BeaconBlockDeneb::<MainnetEthSpec>::empty(&spec));
        let blinded: BeaconBlock<MainnetEthSpec, BlindedPayload<MainnetEthSpec>> =
            full_block.to_ref().into();
        let data = ProposerConsensusData {
            duty: test_duty(),
            version: DataVersion::from(ForkName::Deneb),
            data_ssz: VariableList::new(blinded.as_ssz_bytes()).unwrap(),
        };

        match decode_decided_block::<MainnetEthSpec>(&data) {
            Ok((UnsignedBlock::Blinded(decoded_blinded), None)) => {
                assert_eq!(decoded_blinded, blinded);
            }
            other => panic!("Expected Ok(UnsignedBlock::Blinded(_)), got {:?}", other),
        }
    }

    #[test]
    fn pre_gloas_full_block_contents_decodes_via_fallback() {
        let spec = ChainSpec::mainnet();
        let block = BeaconBlock::Deneb(BeaconBlockDeneb::<MainnetEthSpec>::empty(&spec));
        let full_contents = FullBlockContents::<MainnetEthSpec>::new(
            block,
            Some((VariableList::empty(), VariableList::empty())),
        );
        let data = ProposerConsensusData {
            duty: test_duty(),
            version: DataVersion::from(ForkName::Deneb),
            data_ssz: VariableList::new(full_contents.as_ssz_bytes()).unwrap(),
        };

        match decode_decided_block::<MainnetEthSpec>(&data) {
            Ok((UnsignedBlock::Full(_), None)) => {}
            other => panic!("Expected Ok(UnsignedBlock::Full(_)), got {:?}", other),
        }
    }

    #[test]
    fn pre_gloas_invalid_bytes_rejected() {
        let data = ProposerConsensusData {
            duty: test_duty(),
            version: DataVersion::from(ForkName::Deneb),
            data_ssz: VariableList::new(vec![0xDE, 0xAD, 0xBE, 0xEF]).unwrap(),
        };

        assert!(
            decode_decided_block::<MainnetEthSpec>(&data).is_err(),
            "Expected Err when both decoders fail on garbage bytes"
        );
    }
}

/// # Arguments
/// - `log_name`: The name for the object being signed, used in error logging.
/// - `metric`: The metric updated according to the result.
/// - `action`: The future performing the necessary actions and returning the result to check.
async fn run_and_update_metrics<T>(
    log_name: &'static str,
    metric: &LazyLock<validator_metrics::Result<IntCounterVec>>,
    action: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let result = action.await;
    match &result {
        Ok(_) => {
            validator_metrics::inc_counter_vec(metric, &[validator_metrics::SUCCESS]);
        }
        Err(Error::SameData) => {
            warn!("Skipping signing of previously signed {log_name}",);
            validator_metrics::inc_counter_vec(metric, &[validator_metrics::SAME_DATA]);
        }
        Err(Error::Slashable(NotSafe::UnregisteredValidator(pk))) => {
            error!(
                ?pk,
                "Internal error: validator was not properly registered for slashing protection",
            );
            validator_metrics::inc_counter_vec(metric, &[validator_metrics::UNREGISTERED]);
        }
        Err(Error::Slashable(err)) => {
            error!(?err, "Not signing slashable {log_name}",);
            validator_metrics::inc_counter_vec(metric, &[validator_metrics::SLASHABLE]);
        }
        Err(Error::SpecificError(SpecificError::Timeout)) => {
            warn!("Signing {log_name} timed out - other operators might be offline");
            validator_metrics::inc_counter_vec(metric, &[metrics::TIMEOUT]);
        }
        Err(err) => {
            error!(?err, "Unexpected error while signing {log_name}");
            validator_metrics::inc_counter_vec(metric, &[metrics::OTHER_ERROR]);
        }
    }
    result
}

fn decrypt_key_share(
    operator_key: &Rsa<Private>,
    encrypted_private_key: [u8; ENCRYPTED_KEY_LENGTH],
    pubkey_bytes: PublicKeyBytes,
) -> Result<SecretKey, ()> {
    // the buffer size must be larger than or equal the modulus size
    let mut key_hex = [0; 2048 / 8];
    let length = operator_key
        .private_decrypt(&encrypted_private_key, &mut key_hex, Padding::PKCS1)
        .map_err(|e| error!(?e, validator = %pubkey_bytes, "Share decryption failed"))?;

    let key_hex = from_utf8(&key_hex[..length]).map_err(|err| {
        error!(
            ?err,
            validator = %pubkey_bytes,
            "Share decryption yielded non-utf8 data"
        )
    })?;

    let mut secret_key = [0; 32];
    hex::decode_to_slice(
        key_hex.strip_prefix("0x").unwrap_or(key_hex),
        &mut secret_key,
    )
    .map_err(|err| {
        error!(
            ?err,
            validator = %pubkey_bytes,
            "Decrypted share is not a hex string of size 64"
        )
    })?;

    SecretKey::deserialize(&secret_key)
        .map_err(|err| error!(?err, validator = %pubkey_bytes, "Invalid secret key decrypted"))
}

struct VotingContext {
    /// Cached voting assignments (computed at slot start, reused here)
    voting_assignments: Arc<VotingAssignments>,
    /// The fork-tagged attestation vote for this slot (only available at 1/3 slot from the
    /// beacon node).
    vote: SlotVote,
    /// Head block root a head event fixed as having this slot, when one triggered the context;
    /// `None` on the timer path. Read once at committee-instance start for the SIP-94 same-slot
    /// index check.
    same_slot_head_root: Option<Hash256>,
    /// Committee decisions completed during this slot, used by the later aggregation phase.
    decided_votes: Mutex<HashMap<CommitteeId, SlotVote>>,
}

impl VotingContext {
    /// Remember the first decided vote for a committee in this slot.
    ///
    /// Attestation and sync-message signing share one QBFT instance, so both callers may observe
    /// the same completion. A different second value would violate that shared-instance invariant;
    /// keep the first value so aggregation cannot be redirected by a late conflicting write.
    fn remember_decided_vote(
        &self,
        committee_id: CommitteeId,
        vote: SlotVote,
    ) -> Result<(), SpecificError> {
        let mut decided_votes = self.decided_votes.lock();
        match decided_votes.entry(committee_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(vote);
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                if entry.get() == &vote {
                    Ok(())
                } else {
                    Err(SpecificError::CommitteeDecisionConflict {
                        slot: self.voting_assignments.slot,
                        committee_id,
                        existing_decided_hash: entry.get().qbft_hash(),
                        new_decided_hash: vote.qbft_hash(),
                    })
                }
            }
        }
    }

    /// Return the committee decision when available, otherwise use the slot's local seed vote.
    fn vote_for_committee(&self, committee_id: &CommitteeId) -> SlotVote {
        self.decided_votes
            .lock()
            .get(committee_id)
            .cloned()
            .unwrap_or_else(|| self.vote.clone())
    }
}

/// The slot's agreed attestation vote, tagged by fork.
///
/// Pre-Gloas slots carry a [`BeaconVote`]; Gloas slots carry a [`GloasBeaconVote`], which adds
/// the BN-supplied `attestation_data_index`. The committee QBFT decides over the fork-matching
/// type, so the variant tracks the slot's fork. Collapses to a single variant once `BeaconVote`
/// is retired post-fork.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SlotVote {
    Base(BeaconVote),
    Gloas(GloasBeaconVote),
}

impl SlotVote {
    fn block_root(&self) -> Hash256 {
        match self {
            SlotVote::Base(beacon_vote) => beacon_vote.block_root,
            SlotVote::Gloas(gloas_beacon_vote) => gloas_beacon_vote.block_root,
        }
    }

    fn source(&self) -> Checkpoint {
        match self {
            SlotVote::Base(beacon_vote) => beacon_vote.source,
            SlotVote::Gloas(gloas_beacon_vote) => gloas_beacon_vote.source,
        }
    }
    fn target(&self) -> Checkpoint {
        match self {
            SlotVote::Base(beacon_vote) => beacon_vote.target,
            SlotVote::Gloas(gloas_beacon_vote) => gloas_beacon_vote.target,
        }
    }

    fn index(&self) -> u64 {
        match self {
            SlotVote::Base(_) => 0,
            SlotVote::Gloas(gloas_beacon_vote) => gloas_beacon_vote.attestation_data_index,
        }
    }

    fn decided_index(&self) -> Option<u64> {
        match self {
            SlotVote::Base(_) => None,
            SlotVote::Gloas(gloas_beacon_vote) => Some(gloas_beacon_vote.attestation_data_index),
        }
    }

    fn qbft_hash(&self) -> Hash256 {
        match self {
            SlotVote::Base(beacon_vote) => beacon_vote.hash(),
            SlotVote::Gloas(gloas_beacon_vote) => gloas_beacon_vote.hash(),
        }
    }
}

/// Cached validator voting assignments for a slot.
///
/// This struct caches voting assignments computed at slot start and reuses it at 1/3 slot,
/// eliminating redundant computation. It supports two different counting patterns:
///
/// 1. **Committee messages** (attestation + sync): `+1` per sync validator
/// 2. **Selection proofs** (aggregator committee): `+N` per sync validator (N = subnets)
#[derive(Debug, Clone)]
pub struct VotingAssignments {
    /// The slot this voting assignments is about.
    pub slot: Slot,
    /// The indices of validators that are attesting in this slot.
    pub attesting_validators: Vec<ValidatorIndex>,
    /// The pubkeys of attesting validators mapped to their attestation committee index.
    pub attesting_committees: HashMap<PublicKeyBytes, u64>,
    /// Sync committee validators mapped to the number of original positions in each subnet.
    /// A validator may participate in multiple subnets or occupy several positions in one subnet.
    pub sync_validators_by_subnet: HashMap<ValidatorIndex, HashMap<SyncSubnetId, usize>>,
}

impl VotingAssignments {
    /// Returns a flat list of all sync validator indices.
    ///
    /// Derives this from the keys of `sync_validators_by_subnet`.
    pub fn sync_validators(&self) -> Vec<ValidatorIndex> {
        self.sync_validators_by_subnet.keys().copied().collect()
    }

    /// Counts expected signatures for selection proof collection.
    ///
    /// For each validator in the committee:
    /// - `+1` if the validator is attesting
    /// - `+N` if the validator is in sync committee (N = number of subnets)
    ///
    /// This counting pattern is used for aggregator committee pre-consensus where
    /// each sync validator produces one selection proof per subnet they participate in.
    pub fn selection_proof_count_for_committee<F>(&self, is_in_committee: F) -> usize
    where
        F: Fn(&ValidatorIndex) -> bool,
    {
        let mut count = 0;

        // Count attesting validators: +1 each
        for validator_idx in &self.attesting_validators {
            if is_in_committee(validator_idx) {
                count += 1;
            }
        }

        // Count sync validators: +N each (N = number of subnets)
        for (validator_idx, subnets) in &self.sync_validators_by_subnet {
            if is_in_committee(validator_idx) {
                count += subnets.len();
            }
        }

        count
    }

    /// Counts expected signatures for voting message collection.
    ///
    /// For each validator in the committee:
    /// - `+1` if the validator is attesting
    /// - `+1` if the validator is in sync committee (regardless of subnet count)
    ///
    /// This counting pattern is used for post-consensus attestation and sync committee
    /// voting messages where each validator produces one message regardless of
    /// how many subnets they participate in.
    pub fn voting_message_count_for_committee<F>(&self, is_in_committee: F) -> usize
    where
        F: Fn(&ValidatorIndex) -> bool,
    {
        let mut count = 0;

        // Count attesting validators: +1 each
        for validator_idx in &self.attesting_validators {
            if is_in_committee(validator_idx) {
                count += 1;
            }
        }

        // Count sync validators: +1 each (flat, regardless of subnet count)
        for validator_idx in self.sync_validators_by_subnet.keys() {
            if is_in_committee(validator_idx) {
                count += 1;
            }
        }

        count
    }
}

/// Aggregator-specific voting assignments, cached at the aggregation deadline.
///
/// This struct is separate from `VotingAssignments` because:
/// - `VotingAssignments` is cached at slot start, before selection proofs are computed
/// - `AggregationAssignments` is cached at the aggregation deadline, after selection proofs
///
/// `DutyAndProof.selection_proof.is_some()` indicates `is_aggregator = true`.
///
/// Also tracks multi-subnet sync aggregators. When a validator aggregates for multiple
/// sync subnets, `produce_signed_contribution_and_proof` is called multiple times (once
/// per subnet). The waiter ensures all contributions are collected before starting QBFT.
pub struct AggregationAssignments<E: EthSpec> {
    /// The slot this info is for
    pub slot: Slot,

    /// `Pubkey` -> `committee_index` for aggregating validators
    pub aggregator_committees: HashMap<PublicKeyBytes, u64>,

    /// Multi-subnet sync aggregators (validators aggregating > 1 subnet)
    multi_sync_aggregators: HashMap<PublicKeyBytes, ContributionWaiter<E>>,

    /// Pre-built consensus data per SSV committee (for Boole+)
    /// Maps `CommitteeId` -> `AggregatorCommitteeConsensusData`
    consensus_data_by_ssv_committee: HashMap<CommitteeId, Arc<AggregatorCommitteeConsensusData<E>>>,
}

impl<E: EthSpec> AggregationAssignments<E> {
    /// Get the pre-built consensus data for an SSV committee.
    /// Returns None if fork < Boole or no aggregators in committee.
    pub fn get_consensus_data(
        &self,
        ssv_committee_id: &CommitteeId,
    ) -> Option<Arc<AggregatorCommitteeConsensusData<E>>> {
        self.consensus_data_by_ssv_committee
            .get(ssv_committee_id)
            .cloned()
    }
}

pub struct ContributionWaiter<E: EthSpec> {
    data: RwLock<Vec<ContributionAndProofSigningData<E>>>,
    barrier: Barrier,
}

impl<E: EthSpec> ContributionWaiter<E> {
    fn new(count: usize) -> Self {
        Self {
            data: Default::default(),
            barrier: Barrier::new(count),
        }
    }

    async fn submit_and_wait(
        &self,
        data: ContributionAndProofSigningData<E>,
    ) -> Vec<ContributionAndProofSigningData<E>> {
        self.data.write().await.push(data);
        select! {
            _ = self.barrier.wait() => {}
            _ = sleep(Duration::from_secs(1)) => {
                warn!("Contribution waiter timed out");
            }
        }
        (*self.data.read().await).clone()
    }
}

#[derive(Clone)]
pub struct ContributionAndProofSigningData<E: EthSpec> {
    contribution: SyncCommitteeContribution<E>,
    selection_proof: SyncSelectionProof,
}

struct PreparedSyncContributionBatch<E: EthSpec> {
    callback_message: ContributionAndProof<E>,
    callback_signing_root: Hash256,
    descriptor: Vec<SyncCommitteeBatchEntry>,
}

/// Prepares the exact decided sync contribution root multiset for every Lighthouse callback.
fn prepare_decided_sync_contributions<E: EthSpec>(
    contributions: Contributions<E>,
    callback_subnet: SyncSubnetId,
    aggregator_index: u64,
    domain_hash: Hash256,
) -> Result<PreparedSyncContributionBatch<E>, SpecificError> {
    let mut callback = None;
    let mut descriptor = Vec::with_capacity(contributions.len());

    for contribution in contributions.into_iter().map(Contribution::from) {
        let subnet_id = SyncSubnetId::new(contribution.contribution.subcommittee_index);
        let message = ContributionAndProof {
            aggregator_index,
            contribution: contribution.contribution,
            selection_proof: contribution.selection_proof_sig,
        };
        let signing_root = message.signing_root(domain_hash);

        if callback.is_none() && subnet_id == callback_subnet {
            callback = Some((message, signing_root));
        }
        descriptor.push(SyncCommitteeBatchEntry {
            subnet_id,
            signing_root,
            multiplicity: 1,
        });
    }

    let (callback_message, callback_signing_root) = callback.ok_or(SpecificError::NoDataAgreed)?;

    descriptor.sort_unstable_by_key(|entry| (u64::from(entry.subnet_id), entry.signing_root));

    let mut collapsed: Vec<SyncCommitteeBatchEntry> = Vec::with_capacity(descriptor.len());
    for entry in descriptor {
        match collapsed.last_mut() {
            Some(previous)
                if previous.subnet_id == entry.subnet_id
                    && previous.signing_root == entry.signing_root =>
            {
                previous.multiplicity += entry.multiplicity;
            }
            _ => collapsed.push(entry),
        }
    }

    Ok(PreparedSyncContributionBatch {
        callback_message,
        callback_signing_root,
        descriptor: collapsed,
    })
}

#[derive(Clone)]
enum CollectionMode {
    SingleValidator,
    SingleValidatorBatch {
        /// Subnet requested by the current Lighthouse callback.
        subnet_id: SyncSubnetId,
        /// Canonical descriptor for every unique subnet and signing root pair in this batch.
        descriptor: Vec<SyncCommitteeBatchEntry>,
    },
    Committee {
        /// The number of validator partial signatures this operator batches locally into the
        /// outgoing committee message for the round.
        validator_partial_signature_batch_size: usize,
        /// Identifies which validator partial signatures belong in the same outgoing committee
        /// message.
        base_hash: Hash256,
    },
}

/// Payload of `SpecificError::DecidedRootConflict`: the rejected write and the root it collided
/// with.
#[derive(Debug, Clone)]
pub struct DecidedRootConflict {
    pub validator_pubkey: PublicKeyBytes,
    pub slot: Slot,
    pub existing_root: Hash256,
    pub new_root: Hash256,
}

fn sync_committee_collection_mode(
    callback_subnet: SyncSubnetId,
    descriptor: Vec<SyncCommitteeBatchEntry>,
) -> CollectionMode {
    if descriptor
        .iter()
        .map(|entry| entry.multiplicity)
        .sum::<usize>()
        == 1
    {
        CollectionMode::SingleValidator
    } else {
        CollectionMode::SingleValidatorBatch {
            subnet_id: callback_subnet,
            descriptor,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncSelectionProofAssignmentError {
    Empty,
    MissingCallbackSubnet {
        subnet_id: SyncSubnetId,
    },
    OutOfRangeSubnet {
        subnet_id: SyncSubnetId,
        subnet_count: u64,
    },
    TooManyPositions {
        count: usize,
        max: usize,
    },
}

#[derive(Debug, Clone)]
pub enum SpecificError {
    Unsupported,
    /// The canonical fee snapshot is unavailable or changed since the preference was prepared.
    ProposerPreferenceFeeUnavailable,
    BidFeeRecipient(BidFeeRecipientError),
    SignatureCollectionFailed(CollectionError),
    /// Collection timed out before or during the slot from which peers are expected to have
    /// emitted (SIP-94 §5), allowing shares time to arrive. The caller can retry without treating
    /// this wait as a reconstruction failure.
    CollectionPendingPeerEmission {
        proposal_slot: Slot,
        peers_expected_from_slot: Slot,
    },
    ArithError(ArithError),
    QbftError(QbftError),
    Timeout,
    InvalidQbftData(DecodeError),
    /// Decided consensus data specified a fork with no pinned wire shape (fail closed)
    UnsupportedForkData(ForkName),
    TooManySyncSubnetsToSign,
    NoDataAgreed,
    Metadata,
    MissingIndex,
    SlotClock,
    NotSynced,
    InconsistentDatabase,
    /// Database inconsistency: validator references a cluster that doesn't exist
    ValidatorClusterMismatch {
        validator_pubkey: PublicKeyBytes,
        cluster_id: ClusterId,
    },
    KeyShareDecryptionFailed,
    DataTooLarge(String),
    ClusterLiquidated,
    /// Requested slot has already passed the current cached slot in `VotingAssignments`
    MetadataSlotPassed,
    /// Watch channel for `VotingAssignments` has been closed
    MetadataChannelClosed,
    /// Requested slot has already passed the current cached slot in `AggregationAssignments`
    AggregatorInfoSlotPassed,
    /// Watch channel for `AggregationAssignments` has been closed
    AggregatorInfoChannelClosed,
    /// `produce_selection_proof` called for validator not in
    /// `VotingAssignments.attesting_committees`
    ValidatorNotAttesting {
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
    },
    /// `produce_sync_selection_proof` called for validator not in
    /// `VotingAssignments.sync_validators_by_subnet`
    ValidatorNotInSyncCommittee {
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
    },
    InvalidSyncSelectionProofAssignment {
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
        reason: SyncSelectionProofAssignmentError,
    },
    /// Pre-built consensus data not found for this committee (Boole+)
    ConsensusDataNotFound,
    /// A shared committee QBFT instance returned different decisions to two signing callers.
    CommitteeDecisionConflict {
        slot: Slot,
        committee_id: CommitteeId,
        existing_decided_hash: Hash256,
        new_decided_hash: Hash256,
    },
    /// This committee's aggregate not found in consensus data (Boole+)
    AggregateNotInConsensus(u64),
    /// This subcommittee's contribution not found in consensus data (Boole+)
    ContributionNotInConsensus(u64),
    /// This validator not found in consensus data (Boole+)
    ValidatorNotInConsensus(ValidatorIndex),
    /// Duty data names a slot more than one slot ahead of the local clock. Only a broken or
    /// hostile beacon node produces this.
    SlotTooFarAhead {
        data_slot: Slot,
        current_slot: Slot,
    },
    /// A conflict in the existing stored decided block root for one `(validator, slot)
    /// and an attempt at storing an alternative in its place.
    DecidedRootConflict(Box<DecidedRootConflict>),
    /// No decided block root is stored for `(validator, slot)`.
    DecidedRootUnavailable {
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
    },
    /// The requested slot is more than `MAX_DECIDED_ROOT_AGE_SLOTS` slots behind the current slot.
    DecidedRootStale {
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
        current_slot: Slot,
    },
    /// The envelope slot is before the Gloas fork.
    EnvelopeBeforeGloas {
        slot: Slot,
        fork: ForkName,
    },
    /// The envelope was built externally; only self-build envelopes are signed.
    EnvelopeNotSelfBuild {
        builder_index: u64,
    },
    /// The decided block committed to an external builder's bid, so no self-build envelope
    /// duty exists for the slot, and the reveal belongs to the
    /// external builder. This is an intentional no-op, not a failure.
    EnvelopeExternalBuild {
        builder_index: u64,
    },
    /// This operator does not hold the decided block's locally produced contents.
    EnvelopeNotLocal {
        slot: Slot,
    },
    /// Stateless self-build production did not supply the payload root required by QBFT.
    MissingLocalPayloadRoot,
    /// The envelope duty started at or after the payload-due deadline (50% of the slot), past
    /// which the envelope cannot satisfy this slot.
    EnvelopeDeadlinePassed {
        slot: Slot,
    },
    /// A blinded envelope failed a decision binding against the decided block context
    /// (SIP-94 §6). Carries the first mismatching field.
    EnvelopeBindingMismatch {
        field: &'static str,
    },
    /// The builder's local BN returned an envelope whose payload block hash differs from the
    /// decided bid's.
    EnvelopeBuilderInconsistent {
        local: ExecutionBlockHash,
        decided: ExecutionBlockHash,
    },
    /// The detached `AggregatorCommittee` post-consensus execution died before producing a
    /// result (executor shutdown, spawn refusal, or task panic)
    PostConsensusAborted,
}

impl From<CollectionError> for SpecificError {
    fn from(err: CollectionError) -> SpecificError {
        SpecificError::SignatureCollectionFailed(err)
    }
}

impl From<ArithError> for SpecificError {
    fn from(err: ArithError) -> SpecificError {
        SpecificError::ArithError(err)
    }
}

impl From<QbftError> for SpecificError {
    fn from(err: QbftError) -> SpecificError {
        SpecificError::QbftError(err)
    }
}

impl From<ForkDecodeError> for SpecificError {
    fn from(err: ForkDecodeError) -> SpecificError {
        match err {
            ForkDecodeError::Decode(e) => SpecificError::InvalidQbftData(e),
            ForkDecodeError::UnsupportedFork(fork) => SpecificError::UnsupportedForkData(fork),
        }
    }
}

fn convert_slashing_result(value: Result<Safe, NotSafe>) -> Result<(), Error> {
    match value {
        Ok(Safe::Valid) => Ok(()),
        Ok(Safe::SameData) => Err(Error::SameData),
        Err(not_safe) => Err(Error::Slashable(not_safe)),
    }
}

pub type Error = ValidatorStoreError<SpecificError>;

impl<T: SlotClock, E: EthSpec, C: ConsensusDecider<E> + 'static> ValidatorStore
    for AnchorValidatorStore<T, E, C>
{
    type Error = SpecificError;
    type E = E;

    fn validator_index(&self, pubkey: &PublicKeyBytes) -> Option<u64> {
        self.database
            .state()
            .metadata()
            .get_by(pubkey)
            .and_then(|v| v.index.map(|idx| *idx as u64))
    }

    fn voting_pubkeys<I, F>(&self, filter_func: F) -> I
    where
        I: FromIterator<PublicKeyBytes>,
        F: Fn(DoppelgangerStatus) -> Option<PublicKeyBytes>,
    {
        let state = self.database.state();

        // Treat all shares as `SigningEnabled`
        state
            .shares()
            .values()
            .filter_map(|v| filter_func(DoppelgangerStatus::SigningEnabled(v.validator_pubkey)))
            .filter(|public_key| {
                state
                    .clusters()
                    .get_by(public_key)
                    .is_some_and(|cluster| !cluster.liquidated)
            })
            .collect()
    }

    fn doppelganger_protection_allows_signing(&self, _validator_pubkey: PublicKeyBytes) -> bool {
        // we don't care about doppelgangers
        true
    }

    fn num_voting_validators(&self) -> usize {
        self.database.state().shares().length()
    }

    fn graffiti(&self, validator_pubkey: &PublicKeyBytes) -> Option<Graffiti> {
        self.database
            .state()
            .metadata()
            .get_by(validator_pubkey)
            .map(|metadata| metadata.graffiti)
    }

    fn get_fee_recipient(&self, validator_pubkey: &PublicKeyBytes) -> Option<Address> {
        let state = self.database.state();
        state.metadata().get_by(validator_pubkey).and_then(|v| {
            state
                .clusters()
                .get_by(&v.cluster_id)
                .map(|cluster| cluster.fee_recipient)
        })
    }

    fn determine_builder_boost_factor(&self, _validator_pubkey: &PublicKeyBytes) -> Option<u64> {
        if self.prefer_builder_proposals {
            return Some(u64::MAX);
        }

        self.builder_boost_factor
    }

    /// Runs RANDAO pre-consensus and reconstructs the reveal for this proposer duty.
    ///
    /// Also holds until the configured proposer delay into the slot before returning, so it can
    /// block for as long as that setting allows. Which delay applies (`--proposer-delay-ms` before
    /// Gloas, `--proposer-delay-epbs-ms` from it on) is decided by the fork at the duty's slot. The
    /// reveal is a required parameter of the block request, so Lighthouse cannot ask earlier and
    /// this is the last point Anchor owns before it does. See `await_proposer_delay`.
    async fn randao_reveal(
        &self,
        validator_pubkey: PublicKeyBytes,
        signing_epoch: Epoch,
    ) -> Result<Signature, Error> {
        let span = info_span!(
            "proposer_randao_reveal",
            cluster_size = field::Empty,
            // Includes any proposer delay, and wraps like every other `slot_elapsed_ms` here.
            // `randao_completed_ms` is pre-consensus alone, and does not wrap.
            slot_elapsed_ms = field::Empty,
            clock_slot = field::Empty,
            randao_completed_ms = field::Empty,
            proposer_delay_outcome = field::Empty,
            proposer_delay_waited_ms = field::Empty,
            proposer_delay_source = field::Empty,
            signing_epoch = signing_epoch.as_u64(),
            failure_reason = field::Empty,
            outcome = field::Empty,
            validator_pubkey = %validator_pubkey,
            validator_index = field::Empty,
        );
        let future = async {
            trace!(
                checkpoint = instrumentation::checkpoints::RANDAO_REVEAL_ENTERED,
                "Proposer randao reveal entered"
            );
            let result = async {
                let clock_slot = self.slot_clock.now().ok_or(SpecificError::SlotClock)?;
                Span::current().record("clock_slot", clock_slot.as_u64());

                let domain_hash = self.get_domain(signing_epoch, Domain::Randao);
                let signing_root = signing_epoch.signing_root(domain_hash);

                let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;

                if let Some(validator_idx) = validator.index {
                    Span::current().record("validator_index", *validator_idx);
                }

                let cluster_size = cluster.cluster_members.len();
                Span::current().record("cluster_size", cluster_size);

                let signature = self
                    .collect_signature(
                        PartialSignatureKind::RandaoPartialSig,
                        Role::Proposer,
                        CollectionMode::SingleValidator,
                        &validator,
                        &cluster,
                        signing_root,
                        clock_slot,
                    )
                    .await?;

                // Taken before any wait, so it is not polluted by our own delay. This is what tells
                // an operator whether a configured delay can ever bite.
                let randao_completed = elapsed_in_slot(&self.slot_clock, clock_slot);
                Span::current().record(
                    "randao_completed_ms",
                    randao_completed.map(|elapsed| elapsed.as_millis() as u64),
                );
                if let Some(elapsed) = randao_completed {
                    metrics::observe_duration(&metrics::RANDAO_REVEAL_COMPLETION_OFFSET, elapsed);
                }
                trace!(
                    checkpoint = instrumentation::checkpoints::RANDAO_REVEAL_RECONSTRUCTED,
                    randao_completed_ms = randao_completed.map(|e| e.as_millis() as u64),
                    "Proposer randao reveal reconstructed"
                );

                // Keyed to the duty's epoch (Lighthouse passes the duty slot's epoch), not the
                // clock: forks flip on epoch boundaries, so this is exactly the fork at the duty
                // slot even if entry straddles one.
                let (proposer_delay, delay_source) =
                    proposer_delay_at_epoch(&self.spec, self.proposer_delays, signing_epoch);
                Span::current().record("proposer_delay_source", delay_source);
                await_proposer_delay(proposer_delay, randao_completed).await;

                Ok(signature)
            }
            .await;

            Span::current().record(
                "slot_elapsed_ms",
                determine_slot_elapsed_ms(&self.slot_clock),
            );
            let outcome = instrumentation::outcome_from_result(&result);
            Span::current().record("outcome", outcome);
            match &result {
                Ok(_) => trace!(
                    checkpoint = instrumentation::checkpoints::RANDAO_REVEAL_COMPLETED,
                    outcome = &outcome
                ),
                Err(err) => {
                    let failure_reason = instrumentation::failure_reason(err);
                    warn!(
                        checkpoint = instrumentation::checkpoints::RANDAO_REVEAL_FAILED,
                        outcome = &outcome,
                        failure_reason = &failure_reason
                    );
                    Span::current().record("failure_reason", failure_reason);
                }
            }

            result
        }
        .instrument(span);

        run_and_update_metrics(
            RANDAO_REVEAL_LOG_NAME,
            &metrics::SIGNED_RANDAO_REVEALS_TOTAL,
            future,
        )
        .await
    }

    fn set_validator_index(&self, validator_pubkey: &PublicKeyBytes, index: u64) {
        let Some(maybe_old_idx) = self
            .database
            .state()
            .metadata()
            .get_by(validator_pubkey)
            .map(|v| v.index)
        else {
            warn!(
                validator = validator_pubkey.as_hex_string(),
                "Trying to set index for unknown validator"
            );
            return;
        };

        let index = ValidatorIndex(index as usize);
        if let Some(old_idx) = maybe_old_idx {
            if old_idx != index {
                error!(
                    ?validator_pubkey,
                    db=?old_idx,
                    got=?index,
                    "Inconsistent validator index - database corrupt?"
                );
            }
        } else {
            let result = self
                .database
                .set_validator_indices(HashMap::from([(*validator_pubkey, index)]));
            if let Err(err) = result {
                error!(?err, "Failed to set validator index");
            }
        }
    }

    async fn sign_block(
        &self,
        validator_pubkey: PublicKeyBytes,
        block: UnsignedBlock<E>,
        current_slot: Slot,
        local_payload_root: Option<Hash256>,
    ) -> Result<SignedBlock<E>, Error> {
        let (block_type, block_slot) = match block {
            UnsignedBlock::Full(FullBlockContents::BlockContents(ref contents)) => {
                ("full", contents.block.slot())
            }
            UnsignedBlock::Full(FullBlockContents::Block(ref block)) => ("full", block.slot()),
            UnsignedBlock::Blinded(ref block) => ("blinded", block.slot()),
        };

        let span = info_span!(
            "proposer_sign_block",
            block_type,
            cluster_size = field::Empty,
            clock_slot = current_slot.as_u64(),
            failure_reason = field::Empty,
            proposal_matched = field::Empty,
            outcome = field::Empty,
            slot_elapsed_ms = field::Empty,
            block_slot = block_slot.as_u64(),
            validator_pubkey = %validator_pubkey,
            validator_index = field::Empty,
        );

        let future = async {
            trace!(
                checkpoint = instrumentation::checkpoints::DUTY_ENTRY,
                slot_elapsed_ms = determine_slot_elapsed_ms(&self.slot_clock),
                "Proposer block signing duty entered"
            );

            let result = async {
                if !*self.is_synced.borrow() {
                    return Err(Error::SpecificError(SpecificError::NotSynced));
                }
                let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;

                let cluster_size = cluster.cluster_members.len();
                Span::current().record("cluster_size", cluster_size);

                if let Some(validator_idx) = validator.index {
                    Span::current().record("validator_index", *validator_idx);
                }

                let (blinded_block, local_full_block) = match block {
                    UnsignedBlock::Full(FullBlockContents::BlockContents(contents)) => (
                        contents.block.to_ref().into(),
                        Some((contents.block, Some((contents.kzg_proofs, contents.blobs)))),
                    ),
                    UnsignedBlock::Full(FullBlockContents::Block(block)) => {
                        (block.to_ref().into(), Some((block, None)))
                    }
                    UnsignedBlock::Blinded(block) => (block, None),
                };

                trace!(
                    checkpoint = instrumentation::checkpoints::PRE_CONSENSUS_HANDOFF,
                    slot_elapsed_ms = determine_slot_elapsed_ms(&self.slot_clock),
                    "Handing block to consensus process"
                );

                let decided_block = self
                    .decide_abstract_block(&validator, &cluster, &blinded_block, local_payload_root)
                    .await?;

                trace!(
                    checkpoint = instrumentation::checkpoints::CONSENSUS_DECIDED,
                    "Block consensus completed successfully"
                );

                // Sign the decided block
                let signed_block = match decided_block {
                    UnsignedBlock::Blinded(block) => {
                        self.sign_abstract_block(&validator, &cluster, block, current_slot)
                            .await
                    }
                    UnsignedBlock::Full(block) => {
                        self.sign_abstract_block(
                            &validator,
                            &cluster,
                            BeaconBlock::from(block),
                            current_slot,
                        )
                        .await
                    }
                }?;

                trace!(
                    checkpoint = instrumentation::checkpoints::BLOCK_SIGNED,
                    "Block threshold signature completed"
                );

                let publish_decision =
                    select_publish_block(signed_block, &blinded_block, local_full_block);
                Span::current().record("proposal_matched", publish_decision.proposal_matched);
                trace!(
                    checkpoint = instrumentation::checkpoints::PUBLISH_BLOCK,
                    publish_path = publish_decision.publish_path,
                    "Publish path selected"
                );

                Ok(publish_decision.signed_block)
            }
            .await;

            Span::current().record(
                "slot_elapsed_ms",
                determine_slot_elapsed_ms(&self.slot_clock),
            );
            let outcome = instrumentation::outcome_from_result(&result);
            Span::current().record("outcome", outcome);
            match &result {
                Ok(_) => trace!(
                    checkpoint = instrumentation::checkpoints::DUTY_COMPLETED,
                    outcome = &outcome
                ),
                Err(err) => {
                    let failure_reason = instrumentation::failure_reason(err);
                    warn!(
                        checkpoint = instrumentation::checkpoints::DUTY_FAILED,
                        outcome = &outcome,
                        failure_reason = &failure_reason
                    );
                    Span::current().record("failure_reason", failure_reason);
                }
            }
            result
        }
        .instrument(span);

        run_and_update_metrics(
            BLOCK_LOG_NAME,
            &validator_metrics::SIGNED_BLOCKS_TOTAL,
            future,
        )
        .await
    }

    async fn sign_validator_registration_data(
        &self,
        validator_registration_data: ValidatorRegistrationData,
    ) -> Result<SignedValidatorRegistrationData, Error> {
        let future = async {
            let domain_hash = self.spec.get_builder_application_domain();

            let (validator, cluster) =
                self.get_validator_and_cluster(validator_registration_data.pubkey)?;

            // Go-SSV always uses the start of the current epoch for the timestamp in
            // `ValidatorRegistrationData`, so we need to convert to that. However, it uses the duty
            // slot (which is passed in) for the signature message, so we need to pass that to
            // `collect_signature`.
            let duty_slot = self
                .slot_clock
                .slot_of(Duration::from_secs(validator_registration_data.timestamp))
                .ok_or(SpecificError::SlotClock)?;
            let epoch_start_slot = duty_slot
                .epoch(E::slots_per_epoch())
                .start_slot(E::slots_per_epoch());
            let duration = self
                .slot_clock
                .start_of(epoch_start_slot)
                .ok_or(SpecificError::SlotClock)?;
            let validator_registration_data = ValidatorRegistrationData {
                timestamp: duration.as_secs(),
                ..validator_registration_data
            };

            let signing_root = validator_registration_data.signing_root(domain_hash);

            let signature = self
                .collect_signature(
                    PartialSignatureKind::ValidatorRegistration,
                    Role::ValidatorRegistration,
                    CollectionMode::SingleValidator,
                    &validator,
                    &cluster,
                    signing_root,
                    duty_slot,
                )
                .await?;

            Ok(SignedValidatorRegistrationData {
                message: validator_registration_data,
                signature,
            })
        };

        run_and_update_metrics(
            VALIDATOR_REGISTRATION_LOG_NAME,
            &validator_metrics::SIGNED_VALIDATOR_REGISTRATIONS_TOTAL,
            future,
        )
        .await
    }

    fn sign_aggregate_and_proofs(
        self: &Arc<Self>,
        aggregates: Vec<AggregateToSign<E>>,
    ) -> impl Stream<Item = Result<Vec<SignedAggregateAndProof<E>>, Error>> + Send {
        let this = Arc::clone(self);
        stream::once(async move {
            // Empty input: nothing to sign and no fork to determine.
            let Some(first) = aggregates.first() else {
                return Ok(Vec::new());
            };

            if !this.lighthouse_owns_publication(first.aggregate.data().target.epoch) {
                // Boole+: hand Lighthouse an empty batch, which its publish loop drops silently.
                // Publication ownership lives with the metadata service's publisher, which signs
                // and publishes the decided worklist regardless of whether Lighthouse's duty
                // snapshot saw the selection proofs in time. See
                // [`crate::aggregator_post_consensus`].
                //
                // Lighthouse's request set is its snapshot's view of who aggregates; the
                // publisher only ever sees the decided view. Logging the request set here keeps
                // divergent operator views diagnosable by comparing the two.
                debug!(
                    slot = %first.aggregate.data().slot,
                    requested = aggregates.len(),
                    aggregators = ?aggregates
                        .iter()
                        .map(|agg| agg.aggregator_index)
                        .collect::<Vec<_>>(),
                    "Deferring Lighthouse-requested aggregates to the decided-value publisher"
                );
                return Ok(Vec::new());
            }

            // Pre-Boole: per-validator processing, Lighthouse publishes the results
            let futures = aggregates.into_iter().map(|agg| {
                let this = Arc::clone(&this);
                async move { this.sign_single_aggregate_and_proof(agg).await }
            });
            let results = join_all(futures).await;
            Ok(results.into_iter().filter_map(|r| r.ok()).collect())
        })
    }

    async fn produce_selection_proof(
        &self,
        validator_pubkey: PublicKeyBytes,
        slot: Slot,
    ) -> Result<SelectionProof, Error> {
        let future = async {
            let epoch = slot.epoch(E::slots_per_epoch());
            let domain_hash = self.get_domain(epoch, Domain::SelectionProof);
            let signing_root = slot.signing_root(domain_hash);
            let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;

            // Stop collecting partial signatures at this slot's aggregate-attestation deadline.
            let delay = self.spec.get_aggregate_attestation_due::<E>(slot);

            let signature = if self.fork_schedule.active_fork(epoch) >= Fork::Boole {
                let committee_id = cluster.committee_id();
                let voting_assignments = self.get_voting_assignments(slot).await?;

                // Defensive check: the validator should be present in `VotingAssignments` because
                // both this call and `VotingAssignments` come from `DutiesService`. If not, we
                // have an inconsistency, for example a stale cache after a poll timeout, and
                // should not participate with the wrong batch size.
                if !voting_assignments
                    .attesting_committees
                    .contains_key(&validator_pubkey)
                {
                    return Err(SpecificError::ValidatorNotAttesting {
                        validator_pubkey,
                        slot,
                    }
                    .into());
                }

                // Build a set of validator indices in this committee.
                // This handles divergent operator views, since we only count validators we have
                // shares for.
                let committee_validator_indices =
                    self.get_committee_validator_indices(&committee_id);

                // Count how many selection-proof partial signatures belong in this batch.
                let validator_partial_signature_batch_size = voting_assignments
                    .selection_proof_count_for_committee(|idx| {
                        committee_validator_indices.contains(idx)
                    });

                // Compute a deterministic batch ID. Every operator in the committee must derive
                // the same `base_hash`.
                let batch_id = SelectionProofBatchId::new(slot, committee_id);
                let base_hash = batch_id.hash();

                trace!(
                    %slot,
                    validator_index = ?validator.index,
                    "Producing committee selection proof"
                );

                let collection_mode = CollectionMode::Committee {
                    validator_partial_signature_batch_size,
                    base_hash,
                };

                self.timeout_within_slot(
                    slot,
                    delay,
                    self.collect_signature(
                        PartialSignatureKind::AggregatorCommitteePartialSig,
                        Role::AggregatorCommittee,
                        collection_mode,
                        &validator,
                        &cluster,
                        signing_root,
                        slot,
                    ),
                )
                .await?
            } else {
                // Use the original single-validator path.
                self.timeout_within_slot(
                    slot,
                    delay,
                    self.collect_signature(
                        PartialSignatureKind::SelectionProofPartialSig,
                        Role::Aggregator,
                        CollectionMode::SingleValidator,
                        &validator,
                        &cluster,
                        signing_root,
                        slot,
                    ),
                )
                .await?
            };

            Ok(signature.into())
        };

        run_and_update_metrics(
            SELECTION_PROOF_LOG_NAME,
            &validator_metrics::SIGNED_SELECTION_PROOFS_TOTAL,
            future,
        )
        .await
    }

    async fn produce_sync_selection_proof(
        &self,
        validator_pubkey: &PublicKeyBytes,
        slot: Slot,
        subnet_id: SyncSubnetId,
    ) -> Result<SyncSelectionProof, Error> {
        let future = async {
            let epoch = slot.epoch(E::slots_per_epoch());
            let domain_hash = self.get_domain(epoch, Domain::SyncCommitteeSelectionProof);
            let signing_root = SyncAggregatorSelectionData {
                slot,
                subcommittee_index: subnet_id.into(),
            }
            .signing_root(domain_hash);
            let (validator, cluster) = self.get_validator_and_cluster(*validator_pubkey)?;

            // Stop collecting partial signatures at this slot's sync-contribution deadline.
            let delay = self.spec.get_contribution_message_due::<E>(slot);

            let signature = if self.fork_schedule.active_fork(epoch) >= Fork::Boole {
                // Under Boole, sync selection proofs use the same committee path as attestation
                // selection proofs.
                let committee_id = cluster.committee_id();
                let voting_assignments = self.get_voting_assignments(slot).await?;

                // Defensive check: the validator should be present in `VotingAssignments` because
                // both this call and `VotingAssignments` come from `DutiesService`. If not, we
                // have an inconsistency, for example a stale cache after a poll timeout, and
                // should not participate with the wrong batch size.
                let validator_index = validator.index.ok_or(SpecificError::MissingIndex)?;
                if !voting_assignments
                    .sync_validators_by_subnet
                    .contains_key(&validator_index)
                {
                    return Err(SpecificError::ValidatorNotInSyncCommittee {
                        validator_pubkey: *validator_pubkey,
                        slot,
                    }
                    .into());
                }

                // Build a set of validator indices in this committee.
                // This handles divergent operator views, since we only count validators we have
                // shares for.
                let committee_validator_indices =
                    self.get_committee_validator_indices(&committee_id);

                // Count how many selection-proof partial signatures belong in this batch.
                let validator_partial_signature_batch_size = voting_assignments
                    .selection_proof_count_for_committee(|idx| {
                        committee_validator_indices.contains(idx)
                    });

                // Use the same deterministic batch ID as attestation selection proofs so both
                // attestation and sync selection proofs are sent in one committee message.
                let batch_id = SelectionProofBatchId::new(slot, committee_id);
                let base_hash = batch_id.hash();

                trace!(
                    %slot,
                    ?validator_index,
                    ?subnet_id,
                    "Producing committee sync selection proof"
                );

                let collection_mode = CollectionMode::Committee {
                    validator_partial_signature_batch_size,
                    base_hash,
                };

                self.timeout_within_slot(
                    slot,
                    delay,
                    self.collect_signature(
                        PartialSignatureKind::AggregatorCommitteePartialSig,
                        Role::AggregatorCommittee,
                        collection_mode,
                        &validator,
                        &cluster,
                        signing_root,
                        slot,
                    ),
                )
                .await?
            } else {
                self.timeout_within_slot(slot, delay, async {
                    let validator_index = validator.index.ok_or(SpecificError::MissingIndex)?;
                    // Anchor configures Lighthouse's sync selection-proof lookahead to one slot, so
                    // this proof slot is current and its assignments are published at slot start.
                    // A larger lookahead would make future proof slots wait for their assignments.
                    let voting_assignments = self.get_voting_assignments(slot).await?;
                    let position_counts = voting_assignments
                        .sync_validators_by_subnet
                        .get(&validator_index)
                        .ok_or(SpecificError::ValidatorNotInSyncCommittee {
                            validator_pubkey: *validator_pubkey,
                            slot,
                        })?;
                    let descriptor = self
                        .sync_selection_proof_descriptor(slot, subnet_id, position_counts)
                        .map_err(
                            |reason| SpecificError::InvalidSyncSelectionProofAssignment {
                                validator_pubkey: *validator_pubkey,
                                slot,
                                reason,
                            },
                        )?;

                    let collection_mode = sync_committee_collection_mode(subnet_id, descriptor);
                    self.collect_signature(
                        PartialSignatureKind::ContributionProofs,
                        Role::SyncCommittee,
                        collection_mode,
                        &validator,
                        &cluster,
                        signing_root,
                        slot,
                    )
                    .await
                })
                .await?
            };

            Ok(signature.into())
        };

        run_and_update_metrics(
            SYNC_SELECTION_PROOF_LOG_NAME,
            &validator_metrics::SIGNED_SYNC_SELECTION_PROOFS_TOTAL,
            future,
        )
        .await
    }

    fn sign_sync_committee_signatures(
        self: &Arc<Self>,
        messages: Vec<SyncMessageToSign>,
    ) -> impl Stream<Item = Result<Vec<SyncCommitteeMessage>, Error>> + Send {
        let _span = info_span!("sign_sync_committee_signatures").entered();
        let committee_mapping = self.group_by_committee(messages, |m| m.pubkey);

        // Process each committee concurrently, streaming results as each completes
        let committee_futures: FuturesUnordered<_> = committee_mapping
            .into_iter()
            .map(|(committee_id, (cluster, messages))| {
                let this = Arc::clone(self);
                async move {
                    run_committee_signing(
                        committee_id,
                        messages.len(),
                        &validator_metrics::SIGNED_SYNC_COMMITTEE_MESSAGES_TOTAL,
                        this.sign_committee_sync_committee_signatures(
                            committee_id,
                            cluster,
                            messages,
                        ),
                    )
                    .await
                }
            })
            .collect();

        committee_futures
    }

    fn sign_sync_committee_contributions(
        self: &Arc<Self>,
        contributions: Vec<ContributionToSign<E>>,
    ) -> impl Stream<Item = Result<Vec<SignedContributionAndProof<E>>, Error>> + Send {
        let this = Arc::clone(self);
        stream::once(async move {
            // Empty input: nothing to sign and no fork to determine.
            let Some(first) = contributions.first() else {
                return Ok(Vec::new());
            };

            if !this
                .lighthouse_owns_publication(first.contribution.slot.epoch(E::slots_per_epoch()))
            {
                // Boole+: hand Lighthouse an empty batch, which its publish loop drops silently.
                // Publication ownership lives with the metadata service's publisher, which signs
                // and publishes the decided worklist regardless of whether Lighthouse's duty
                // snapshot saw the sync selection proofs in time. See
                // [`crate::aggregator_post_consensus`].
                //
                // Lighthouse's request set is its snapshot's view of who aggregates; the
                // publisher only ever sees the decided view. Logging the request set here keeps
                // divergent operator views diagnosable by comparing the two.
                debug!(
                    slot = %first.contribution.slot,
                    // Lighthouse requests contributions per subnet, so one call is one subnet;
                    // the publisher's logs key on subcommittee index, and this field is the join.
                    subnet = first.contribution.subcommittee_index,
                    requested = contributions.len(),
                    aggregators = ?contributions
                        .iter()
                        .map(|contrib| contrib.aggregator_index)
                        .collect::<Vec<_>>(),
                    "Deferring Lighthouse-requested contributions to the decided-value publisher"
                );
                return Ok(Vec::new());
            }

            // Pre-Boole: per-validator processing, Lighthouse publishes the results
            let futures = contributions.into_iter().map(|contrib| {
                let this = Arc::clone(&this);
                async move { this.sign_single_sync_committee_contribution(contrib).await }
            });
            let results = join_all(futures).await;
            Ok(results.into_iter().filter_map(|r| r.ok()).collect())
        })
    }

    // stolen from lighthouse
    /// Prune the slashing protection database so that it remains performant.
    ///
    /// This function will only do actual pruning periodically, so it should usually be
    /// cheap to call. The `first_run` flag can be used to print a more verbose message when pruning
    /// runs.
    fn prune_slashing_protection_db(&self, current_epoch: Epoch, first_run: bool) {
        // Attempt to prune every SLASHING_PROTECTION_HISTORY_EPOCHs, with a tolerance for
        // missing the epoch that aligns exactly.
        let mut last_prune = self.slashing_protection_last_prune.lock();
        if current_epoch / SLASHING_PROTECTION_HISTORY_EPOCHS
            <= *last_prune / SLASHING_PROTECTION_HISTORY_EPOCHS
        {
            return;
        }

        if first_run {
            info!(
                "epoch" = %current_epoch,
                "msg" = "pruning may take several minutes the first time it runs",
                "Pruning slashing protection DB",
            );
        } else {
            info!(
                "epoch" = %current_epoch,
                "Pruning slashing protection DB",
            );
        }

        let _timer =
            validator_metrics::start_timer(&validator_metrics::SLASHING_PROTECTION_PRUNE_TIMES);

        let new_min_target_epoch = current_epoch.saturating_sub(SLASHING_PROTECTION_HISTORY_EPOCHS);
        let new_min_slot = new_min_target_epoch.start_slot(E::slots_per_epoch());

        let all_pubkeys: Vec<_> = self.voting_pubkeys(DoppelgangerStatus::ignored);

        if let Err(e) = self
            .slashing_protection
            .prune_all_signed_attestations(all_pubkeys.iter(), new_min_target_epoch)
        {
            error!(
                "error" = ?e,
                "Error during pruning of signed attestations",
            );
            return;
        }

        if let Err(e) = self
            .slashing_protection
            .prune_all_signed_blocks(all_pubkeys.iter(), new_min_slot)
        {
            error!(
                "error" = ?e,
                "Error during pruning of signed blocks",
            );
            return;
        }

        *last_prune = current_epoch;

        info!("Completed pruning of slashing protection DB");
    }

    fn proposal_data(&self, pubkey: &PublicKeyBytes) -> Option<ProposalData> {
        let state = self.database.state();
        let validator = state.metadata().get_by(pubkey)?;

        let validator_index = validator.index.map(|idx| *idx as u64);
        let cluster = state.clusters().get_by(&validator.cluster_id);
        let fee_recipient = cluster.map(|c| c.fee_recipient);

        Some(ProposalData {
            validator_index,
            fee_recipient,
            gas_limit: self
                .gas_limit_overrides
                .registrations
                .map_or(DEFAULT_GAS_LIMIT, NonZeroU64::get),
            builder_proposals: true,
        })
    }

    /// Used by the Lighthouse proposer-preferences service. Missing coverage defers this
    /// preference to a later poll without changing proposer preparation or request auth.
    /// The proposal epoch keeps gas selection stable across lookahead and re-emission (SIP-94 §5).
    fn proposal_data_at_epoch(
        &self,
        pubkey: &PublicKeyBytes,
        epoch: Epoch,
    ) -> Option<ProposalData> {
        let gas_limit = self.proposer_preference_gas_limit(epoch);
        if !self.spec.fork_name_at_epoch(epoch).gloas_enabled() {
            return Some(ProposalData {
                gas_limit,
                ..self.proposal_data(pubkey)?
            });
        }
        let (owner, validator_index) = {
            let state = self.database.state();
            let validator = state.metadata().get_by(pubkey)?;
            let cluster = state.clusters().get_by(&validator.cluster_id)?;
            (cluster.owner, validator.index.map(|idx| *idx as u64))
        };
        let fee_recipient = self.proposer_preference_fee_recipient(owner, epoch)?;
        Some(ProposalData {
            validator_index,
            fee_recipient: Some(fee_recipient),
            gas_limit,
            builder_proposals: true,
        })
    }

    fn sign_attestations(
        self: &Arc<Self>,
        attestations: Vec<AttestationToSign>,
    ) -> impl Stream<Item = Result<Vec<SingleAttestation>, Error>> + Send {
        if !*self.is_synced.borrow() {
            return Either::Left(stream::once(futures::future::ready(Err(
                Error::SpecificError(SpecificError::NotSynced),
            ))));
        }

        let _span = info_span!("sign_attestations").entered();
        let committee_mapping = self.group_by_committee(attestations, |a| a.pubkey);

        // Process each committee concurrently, streaming results as each completes.
        // Each committee runs consensus + batch signing + slashing protection independently.
        let committee_futures: FuturesUnordered<_> = committee_mapping
            .into_iter()
            .map(|(committee_id, (cluster, attestations))| {
                let this = Arc::clone(self);
                async move {
                    let signed = match this
                        .sign_committee_attestations(committee_id, cluster, attestations)
                        .await
                    {
                        Ok(signed) if signed.is_empty() => return Ok(Vec::new()),
                        Ok(signed) => signed,
                        Err(e) => {
                            error!(?committee_id, error = ?e, "Failed to sign committee attestations");
                            return Ok(Vec::new());
                        }
                    };

                    // Check slashing protection on a blocking thread
                    let vs = Arc::clone(&this);
                    this.task_executor
                        .spawn_blocking_handle(
                            move || vs.slashing_protection_attestations(signed),
                            "slashing_protect_attestations",
                        )
                        .ok_or(Error::ExecutorError)?
                        .await
                        .map_err(|_| Error::ExecutorError)?
                }
            })
            .collect();

        Either::Right(committee_futures)
    }

    async fn sign_execution_payload_envelope(
        &self,
        validator_pubkey: PublicKeyBytes,
        envelope: ExecutionPayloadEnvelope<E>,
    ) -> Result<SignedExecutionPayloadEnvelope<E>, Error> {
        let slot = envelope.slot();
        let span = info_span!(
            "sign_execution_payload_envelope",
            slot = slot.as_u64(),
            %validator_pubkey,
            validator_index = field::Empty,
            outcome = field::Empty,
        );

        async move {
            if !*self.is_synced.borrow() {
                return Err(Error::SpecificError(SpecificError::NotSynced));
            }
            let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;
            let validator_index = validator.index.ok_or(SpecificError::MissingIndex)?;
            Span::current().record("validator_index", *validator_index);

            let fork = self.spec.fork_name_at_slot::<E>(slot);
            if !fork.gloas_enabled() {
                return Err(Error::SpecificError(SpecificError::EnvelopeBeforeGloas {
                    slot,
                    fork,
                }));
            }
            if envelope.builder_index != BUILDER_INDEX_SELF_BUILD {
                return Err(Error::SpecificError(SpecificError::EnvelopeNotSelfBuild {
                    builder_index: envelope.builder_index,
                }));
            }
            let current_slot = self.slot_clock.now().ok_or(SpecificError::SlotClock)?;
            if slot > current_slot {
                return Err(Error::GreaterThanCurrentSlot { slot, current_slot });
            }

            let context = self.get_decided_block_context(validator_pubkey, slot)?;

            let record_outcome = |outcome: &str| {
                metrics::inc_counter_vec(&metrics::ENVELOPE_SIGNING_OUTCOMES, &[outcome]);
                Span::current().record("outcome", outcome);
            };

            // External builders publish their own envelopes; this callback only serves self-builds.
            if context.builder_index != BUILDER_INDEX_SELF_BUILD {
                info!(
                    builder_index = context.builder_index,
                    "Decided block used an external builder's bid, skipping the self-build envelope duty (expected)"
                );
                record_outcome(metrics::ENVELOPE_OUTCOME_EXTERNAL_BUILD);
                return Err(Error::SpecificError(SpecificError::EnvelopeExternalBuild {
                    builder_index: context.builder_index,
                }));
            }

            // A valid signature alone is not publishable without the decided payload bytes.
            if !context.built_locally {
                return Err(Error::SpecificError(SpecificError::EnvelopeNotLocal { slot }));
            }

            let deadline = self
                .envelope_deadline(slot)
                .inspect_err(|_| record_outcome(metrics::ENVELOPE_OUTCOME_FAILED))?;

            if envelope.payload.block_hash != context.block_hash {
                warn!(
                    local = ?envelope.payload.block_hash,
                    decided = ?context.block_hash,
                    "Local envelope's execution block hash differs from the decided bid"
                );
                record_outcome(metrics::ENVELOPE_OUTCOME_FAILED);
                return Err(Error::SpecificError(
                    SpecificError::EnvelopeBuilderInconsistent {
                        local: envelope.payload.block_hash,
                        decided: context.block_hash,
                    },
                ));
            }
            // Blind here rather than up front: hashing the full payload is the costly step, and
            // only this builder path uses the result.
            let local_blinded = BlindedExecutionPayloadEnvelope::from_full(&envelope);
            context.validate_blinded(&local_blinded).map_err(|err| {
                warn!(?err, "Local envelope failed the decision bindings");
                record_outcome(metrics::ENVELOPE_OUTCOME_FAILED);
                Error::SpecificError(err)
            })?;

            let epoch = slot.epoch(E::slots_per_epoch());
            let domain_hash = self.get_domain(epoch, Domain::BeaconBuilder);
            let signing_root = local_blinded.signing_root(domain_hash);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let signature = Self::collect_within(
                remaining,
                async {
                    let metadata = self.signature_metadata(
                        PartialSignatureKind::PostConsensus, Role::Proposer, &cluster, slot,
                    )?;
                    let block_signing_root = SigningData {
                        object_root: context.beacon_block_root,
                        domain: self.get_domain(epoch, Domain::BeaconProposer),
                    }.tree_hash_root();
                    self.signature_collector.wait_for_registered_signature(
                        metadata, validator_index, validator_pubkey, signing_root,
                        Some(block_signing_root),
                    ).await.map(|signature| (*signature).clone()).map_err(|err| {
                        Error::SpecificError(SpecificError::from(err))
                    })
                },
            )
            .await
            .inspect_err(|err| {
                warn!(?err, "Envelope signature collection failed");
                record_outcome(metrics::ENVELOPE_OUTCOME_FAILED);
            })?;

            record_outcome(metrics::ENVELOPE_OUTCOME_PUBLISHED);
            Ok(SignedExecutionPayloadEnvelope {
                message: envelope,
                signature,
            })
        }
        .instrument(span)
        .await
    }

    async fn sign_payload_attestation(
        &self,
        validator_pubkey: PublicKeyBytes,
        data: PayloadAttestationData,
    ) -> Result<PayloadAttestationMessage, Error> {
        // LH fetched `data` either early, from the beacon node that reported the payload available
        // (only when it matched that block root with payload and blob data both present), or at the
        // 75% slot cutoff, and abstained on no-block already. So this method only signs what it is
        // handed: no beacon node fetch and no slashing protection.
        let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;
        // Resolve the beacon index up front: the message needs it anyway, and a missing index
        // must surface as a pre-collection error rather than routing through the
        // collection-failure reporter.
        let validator_index = validator.index.ok_or(SpecificError::MissingIndex)?;

        let epoch = data.slot.epoch(E::slots_per_epoch());
        let domain_hash = self.get_domain(epoch, Domain::PTCAttester);
        let signing_root = data.signing_root(domain_hash);

        // Peers drop a payload attestation once `data.slot` is no longer current, so bound the
        // wait at slot end rather than hanging until collector eviction (#1218). The saturating
        // slot/duration math cannot panic; `duration_to_slot` is avoided because its `None`
        // would conflate an expired duty with a broken clock.
        let now = self
            .slot_clock
            .now_duration()
            .ok_or(SpecificError::SlotClock)?;

        // `data.slot` also sizes that bound, so an unchecked far-future value from a broken or
        // hostile beacon node would re-open the unbounded wait (and peers reject future-slot PTC
        // partials outright). One slot of headroom covers boundary clock skew.
        let current_slot = self
            .slot_clock
            .slot_of(now)
            .ok_or(SpecificError::SlotClock)?;
        if data.slot > current_slot + 1 {
            return Err(SpecificError::SlotTooFarAhead {
                data_slot: data.slot,
                current_slot,
            }
            .into());
        }

        let slot_end = self
            .slot_clock
            .start_of(data.slot + 1)
            .ok_or(SpecificError::SlotClock)?;
        let remaining = slot_end.saturating_sub(now);

        // An expired duty deliberately skips even the partial-signature broadcast.
        let collected = Self::collect_within(
            remaining,
            self.collect_signature(
                PartialSignatureKind::PTCAttester,
                Role::PTCAttester,
                CollectionMode::SingleValidator,
                &validator,
                &cluster,
                signing_root,
                data.slot,
            ),
        )
        .await;

        let signature = match collected {
            Ok(signature) => signature,
            Err(err) => {
                self.report_ptc_collection_failure(&err, &validator_pubkey, data.slot);
                return Err(err);
            }
        };

        Ok(PayloadAttestationMessage {
            validator_index: validator_index.into(),
            data,
            signature,
        })
    }

    async fn sign_proposer_preferences(
        &self,
        validator_pubkey: PublicKeyBytes,
        preferences: ProposerPreferences,
    ) -> Result<SignedProposerPreferences, Error> {
        let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;

        // Decline elapsed proposal slots, mirroring the request-auth decline below: after a
        // restart the Lighthouse proposer-preferences service re-signs every unpublished
        // current-epoch duty, including slots that have already passed (its
        // `preferences_to_publish` filters on the published set only, which a restart empties).
        // Quorum for those is unreachable (peers broadcast once and will not re-sign), so
        // waiting the bounded window per elapsed duty head-of-line-blocks the sequential loop
        // and each failure would pollute the divergence metric. Same outcome as a timeout for
        // the caller, minus the wait, the broadcast, and the reporter.
        let current_slot = self.slot_clock.now().ok_or(SpecificError::SlotClock)?;
        let epoch = preferences.proposal_slot.epoch(E::slots_per_epoch());
        let gloas = self.spec.fork_name_at_epoch(epoch).gloas_enabled();
        if preferences.proposal_slot < current_slot
            || (gloas && preferences.proposal_slot == current_slot)
        {
            debug!(
                validator_index = preferences.validator_index,
                proposal_slot = %preferences.proposal_slot,
                "Declining proposer preferences signing for an elapsed proposal slot"
            );
            return Err(Error::SpecificError(
                SpecificError::SignatureCollectionFailed(CollectionError::CollectionTimeout),
            ));
        }

        // The proposal data can become stale both before signing and while awaiting quorum.
        let check_fee = || {
            if gloas
                && self.proposer_preference_fee_recipient(cluster.owner, epoch)
                    != Some(preferences.fee_recipient)
            {
                return Err(Error::SpecificError(
                    SpecificError::ProposerPreferenceFeeUnavailable,
                ));
            }
            Ok(())
        };
        check_fee()?;

        let domain = self.get_domain(epoch, Domain::ProposerPreferences);
        let signing_root = preferences.signing_root(domain);

        // Envelope slot = the duty's proposal_slot (SIP-94 §5/§7), NOT slot_clock.now() and NOT
        // epoch-start. It becomes PartialSignatureMessages.slot on the wire, which peers accept via
        // the ProposerPreferences earliness allowance and validate proposer-assignment against
        // (#1062). A future proposal_slot also keeps the collector alive until that slot passes.
        let proposal_slot = preferences.proposal_slot;

        // Bound the wait so a no-quorum validator cannot head-of-line-block the LH service's
        // sequential per-validator loop (see `PROPOSER_PREFERENCES_COLLECTION_TIMEOUT_SLOTS`).
        let mut collection_timeout =
            self.spec.get_slot_duration() * PROPOSER_PREFERENCES_COLLECTION_TIMEOUT_SLOTS;
        if gloas {
            let remaining = self
                .slot_clock
                .duration_to_slot(proposal_slot)
                .ok_or(SpecificError::SlotClock)?;
            collection_timeout = collection_timeout.min(remaining);
        }

        let collected = Self::collect_within(
            collection_timeout,
            self.collect_signature(
                PartialSignatureKind::ProposerPreferences,
                Role::ProposerPreferences,
                CollectionMode::SingleValidator,
                &validator,
                &cluster,
                signing_root,
                proposal_slot,
            ),
        )
        .await;

        let signature = match collected {
            Ok(signature) => signature,
            Err(err) => {
                return Err(self.report_proposer_preferences_collection_failure(
                    err,
                    &preferences,
                    signing_root,
                ));
            }
        };
        if gloas && self.slot_clock.now().ok_or(SpecificError::SlotClock)? >= proposal_slot {
            return Err(Error::SpecificError(
                SpecificError::SignatureCollectionFailed(CollectionError::CollectionTimeout),
            ));
        }
        check_fee()?;

        validator_metrics::inc_counter_vec(
            &metrics::SIGNED_PROPOSER_PREFERENCES_TOTAL,
            &[validator_metrics::SUCCESS],
        );

        Ok(SignedProposerPreferences {
            message: preferences,
            signature,
        })
    }

    async fn sign_request_auth_v1(
        &self,
        validator_pubkey: PublicKeyBytes,
        request_auth_v1: RequestAuth,
    ) -> Result<SignedRequestAuth, Error> {
        let (validator, cluster) = self.get_validator_and_cluster(validator_pubkey)?;

        // Fixed application domain (builder-specs #165): genesis fork version, zeroed
        // genesis_validators_root. Unlike `Domain::ProposerPreferences` it never varies across
        // fork boundaries, so there is no epoch-keyed `get_domain` call here.
        let domain_hash = self.spec.get_request_auth_domain();
        let signing_root = request_auth_v1.signing_root(domain_hash);

        // Envelope slot = the proposal slot the auth is for, as for ProposerPreferences: it
        // becomes `PartialSignatureMessages.slot` on the wire, peers validate proposer assignment
        // against it, and it keys the collector's lifetime. The slot is also tree-hashed into
        // `signing_root` (as it is for ProposerPreferences), so a given root always carries the
        // same slot.
        let proposal_slot = request_auth_v1.slot;

        let bound = match self.request_auth_collection_bound(proposal_slot)? {
            RequestAuthCollectionBound::Bounded(bound) => bound,
            RequestAuthCollectionBound::DeclinePastSlot => {
                debug!(
                    ?validator_pubkey,
                    proposal_slot = %request_auth_v1.slot,
                    "Declining request auth signing for an elapsed proposal slot"
                );
                return Err(Error::SpecificError(
                    SpecificError::SignatureCollectionFailed(CollectionError::CollectionTimeout),
                ));
            }
        };

        let collected = Self::collect_within(
            bound,
            self.collect_signature(
                PartialSignatureKind::RequestAuth,
                Role::ProposerPreferences,
                CollectionMode::SingleValidator,
                &validator,
                &cluster,
                signing_root,
                proposal_slot,
            ),
        )
        .await;

        let signature = match collected {
            Ok(signature) => signature,
            Err(err) => {
                return Err(self.report_request_auth_collection_failure(
                    err,
                    &validator_pubkey,
                    &request_auth_v1,
                    signing_root,
                ));
            }
        };

        validator_metrics::inc_counter_vec(
            &metrics::SIGNED_REQUEST_AUTH_TOTAL,
            &[validator_metrics::SUCCESS],
        );

        Ok(SignedRequestAuth {
            message: request_auth_v1,
            signature,
        })
    }
}

struct PublishDecision<E: EthSpec> {
    signed_block: SignedBlock<E>,
    proposal_matched: bool,
    publish_path: &'static str,
}

const PUBLISH_PATH_RECONSTRUCTED_FULL_BLOCK_AS_LEADER: &str = "reconstructed_full_block_as_leader";
const PUBLISH_PATH_BLINDED_BLOCK_AS_LEADER: &str = "blinded_block_as_leader";
const PUBLISH_PATH_BLINDED_BLOCK_NOT_LEADER: &str = "blinded_block_not_leader";
const PUBLISH_PATH_FULL_BLOCK_DIRECTLY: &str = "full_block_directly";

fn select_publish_block<E: EthSpec>(
    signed_block: SignedBlock<E>,
    original_blinded_block: &BeaconBlock<E, BlindedPayload<E>>,
    local_full_block: Option<BlockContentsTuple<E>>,
) -> PublishDecision<E> {
    match signed_block {
        SignedBlock::Blinded(signed_blinded_block) => {
            let proposal_matched = signed_blinded_block.signed_block_header().message
                == original_blinded_block.block_header();

            if !proposal_matched {
                return PublishDecision {
                    signed_block: SignedBlock::Blinded(signed_blinded_block),
                    proposal_matched,
                    publish_path: PUBLISH_PATH_BLINDED_BLOCK_NOT_LEADER,
                };
            }

            match local_full_block {
                Some((full_block, proofs_and_blobs)) => {
                    let signed_full_block = SignedBeaconBlock::from_block(
                        full_block,
                        signed_blinded_block.signature().clone(),
                    );

                    PublishDecision {
                        signed_block: SignedBlock::Full(PublishBlockRequest::new(
                            Arc::new(signed_full_block),
                            proofs_and_blobs,
                        )),
                        proposal_matched,
                        publish_path: PUBLISH_PATH_RECONSTRUCTED_FULL_BLOCK_AS_LEADER,
                    }
                }
                None => PublishDecision {
                    signed_block: SignedBlock::Blinded(signed_blinded_block),
                    proposal_matched,
                    publish_path: PUBLISH_PATH_BLINDED_BLOCK_AS_LEADER,
                },
            }
        }
        SignedBlock::Full(signed_block) => PublishDecision {
            signed_block: SignedBlock::Full(signed_block),
            proposal_matched: false,
            publish_path: PUBLISH_PATH_FULL_BLOCK_DIRECTLY,
        },
    }
}

trait SignableBlock<E: EthSpec>: Debug + Encode {
    type Payload: AbstractExecPayload<E>;

    fn as_block(&self) -> BeaconBlockRef<'_, E, Self::Payload>;
    fn to_signed_block(self, signature: Signature) -> SignedBlock<E>;
}

impl<E: EthSpec> SignableBlock<E> for BlockContents<E> {
    type Payload = FullPayload<E>;

    fn as_block(&self) -> BeaconBlockRef<'_, E, Self::Payload> {
        self.block.to_ref()
    }

    fn to_signed_block(self, signature: Signature) -> SignedBlock<E> {
        SignedBlock::Full(PublishBlockRequest::new(
            Arc::new(SignedBeaconBlock::from_block(self.block, signature)),
            Some((self.kzg_proofs, self.blobs)),
        ))
    }
}

impl<E: EthSpec> SignableBlock<E> for BeaconBlock<E, FullPayload<E>> {
    type Payload = FullPayload<E>;

    fn as_block(&self) -> BeaconBlockRef<'_, E, Self::Payload> {
        self.to_ref()
    }

    fn to_signed_block(self, signature: Signature) -> SignedBlock<E> {
        SignedBlock::Full(PublishBlockRequest::new(
            Arc::new(SignedBeaconBlock::from_block(self, signature)),
            None,
        ))
    }
}

impl<E: EthSpec> SignableBlock<E> for BeaconBlock<E, BlindedPayload<E>> {
    type Payload = BlindedPayload<E>;

    fn as_block(&self) -> BeaconBlockRef<'_, E, Self::Payload> {
        self.to_ref()
    }

    fn to_signed_block(self, signature: Signature) -> SignedBlock<E> {
        SignedBlock::Blinded(Arc::new(SignedBlindedBeaconBlock::from_block(
            self, signature,
        )))
    }
}

#[cfg(test)]
mod testing;

#[cfg(test)]
mod tests {
    use super::*;

    // ═══════════════════════════════════════════════════════════════════════════════
    // Proposer delay
    // ═══════════════════════════════════════════════════════════════════════════════

    /// Decision for `delay_ms` when pre-consensus finished `elapsed_ms` into the slot.
    fn decision_at(delay_ms: u64, elapsed_ms: u64) -> ProposerDelayDecision {
        proposer_delay_decision_at(
            Duration::from_millis(delay_ms),
            Some(Duration::from_millis(elapsed_ms)),
        )
    }

    #[test]
    fn elapsed_in_slot_does_not_wrap_when_a_duty_overruns() {
        const SLOT_DURATION: Duration = Duration::from_secs(12);
        let clock =
            slot_clock::ManualSlotClock::new(Slot::new(0), Duration::from_secs(0), SLOT_DURATION);
        let duty_slot = Slot::new(100);
        clock.set_slot(duty_slot.as_u64());

        assert_eq!(elapsed_in_slot(&clock, duty_slot), Some(Duration::ZERO));
        clock.advance_time(Duration::from_millis(300));
        assert_eq!(
            elapsed_in_slot(&clock, duty_slot),
            Some(Duration::from_millis(300))
        );

        // Past the end of the duty's slot the offset must keep growing; a shrinking one would
        // re-arm the floor. `determine_slot_elapsed_ms` reports this same instant as a fresh 300ms.
        clock.advance_time(SLOT_DURATION);
        assert_eq!(
            elapsed_in_slot(&clock, duty_slot),
            Some(SLOT_DURATION + Duration::from_millis(300))
        );
        assert_eq!(determine_slot_elapsed_ms(&clock), Some(300));
    }

    #[test]
    fn proposer_delay_zero_is_disabled() {
        // Must stay distinguishable from "configured but did not bite".
        assert_eq!(decision_at(0, 0), ProposerDelayDecision::Disabled);
        assert_eq!(decision_at(0, 5_000), ProposerDelayDecision::Disabled);
    }

    #[test]
    fn proposer_delay_waits_out_the_remainder_only() {
        // Finished 100ms in with a 300ms floor leaves 200ms: an offset, not 300ms of added latency.
        assert_eq!(
            decision_at(300, 100),
            ProposerDelayDecision::Waited(Duration::from_millis(200))
        );
        assert_eq!(
            decision_at(300, 0),
            ProposerDelayDecision::Waited(Duration::from_millis(300))
        );
    }

    #[test]
    fn proposer_delay_does_not_wait_once_the_target_has_passed() {
        // A late duty must not be delayed further.
        assert_eq!(decision_at(300, 301), ProposerDelayDecision::TargetPassed);
        assert_eq!(decision_at(300, 4_000), ProposerDelayDecision::TargetPassed);
    }

    #[test]
    fn proposer_delay_target_boundary_is_not_a_wait() {
        // Guards against a zero-length sleep being reported as a wait.
        assert_eq!(decision_at(300, 300), ProposerDelayDecision::TargetPassed);
    }

    #[test]
    fn proposer_delay_fails_open_without_a_clock() {
        // An unavailable clock must never block a proposal.
        assert_eq!(
            proposer_delay_decision_at(Duration::from_millis(300), None),
            ProposerDelayDecision::ClockUnavailable
        );
    }

    #[test]
    fn proposer_delay_handles_a_duty_that_overran_its_slot() {
        // A duty longer than a full slot arrives as a large elapsed value, and must read as
        // "already past the target", never as a fresh duty with time to spare.
        assert_eq!(
            decision_at(300, 12_100),
            ProposerDelayDecision::TargetPassed
        );
        assert_eq!(
            proposer_delay_decision_at(Duration::from_millis(300), Some(Duration::MAX)),
            ProposerDelayDecision::TargetPassed
        );
    }

    /// Time is paused, so `sleep` advances the clock without spending any, and
    /// [`tokio::time::Instant`] observes that same virtual clock. These assert the wait is actually
    /// applied, which the decision tests above cannot: they only prove what was decided.
    #[tokio::test(start_paused = true)]
    async fn await_proposer_delay_sleeps_only_the_remainder() {
        let started = Instant::now();
        await_proposer_delay(Duration::from_millis(300), Some(Duration::from_millis(100))).await;
        assert_eq!(started.elapsed(), Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn await_proposer_delay_never_sleeps_without_a_wait() {
        // Every no-wait decision must return promptly: an overdue duty, a missing clock, and the
        // disabled default. A regression here would delay a proposal that has no time to spare.
        for (delay_ms, elapsed) in [
            (300, Some(Duration::from_millis(400))),
            (300, None),
            (0, Some(Duration::ZERO)),
        ] {
            let started = Instant::now();
            await_proposer_delay(Duration::from_millis(delay_ms), elapsed).await;
            assert_eq!(
                started.elapsed(),
                Duration::ZERO,
                "delay={delay_ms}ms elapsed={elapsed:?} must not sleep"
            );
        }
    }

    #[test]
    fn proposer_delay_outcome_labels_are_stable() {
        // These label values are a dashboard contract, and they are documented by name in
        // docs/docs/pages/mev_configuration.mdx. Renaming one silently breaks operator queries,
        // and duplicating one silently merges two metric series.
        assert_eq!(ProposerDelayDecision::Disabled.as_str(), "disabled");
        assert_eq!(
            ProposerDelayDecision::TargetPassed.as_str(),
            "target_passed"
        );
        assert_eq!(
            ProposerDelayDecision::Waited(Duration::from_millis(1)).as_str(),
            "waited"
        );
        assert_eq!(
            ProposerDelayDecision::ClockUnavailable.as_str(),
            "clock_unavailable"
        );
    }

    #[test]
    fn proposer_delay_only_waited_yields_a_wait() {
        assert_eq!(
            ProposerDelayDecision::Waited(Duration::from_millis(200)).wait(),
            Some(Duration::from_millis(200))
        );
        assert!(ProposerDelayDecision::Disabled.wait().is_none());
        assert!(ProposerDelayDecision::TargetPassed.wait().is_none());
        assert!(ProposerDelayDecision::ClockUnavailable.wait().is_none());
    }

    /// Distinct values on both sides so a swapped branch cannot pass.
    const BOUNDARY_TEST_DELAYS: ProposerDelays = ProposerDelays {
        pre_gloas: Duration::from_millis(300),
        gloas: Duration::from_millis(700),
    };

    /// Mainnet spec with Gloas scheduled at the given epoch. `None` is passed explicitly rather
    /// than relying on the mainnet default, so these tests survive a pin that schedules Gloas.
    fn spec_with_gloas(gloas_fork_epoch: Option<Epoch>) -> ChainSpec {
        let mut spec = ChainSpec::mainnet();
        spec.gloas_fork_epoch = gloas_fork_epoch;
        spec
    }

    /// Forks activate at the first slot of their epoch, so the epoch boundary here is exactly
    /// the Gloas boundary slot.
    #[test]
    fn proposer_delay_switches_at_the_gloas_activation_epoch() {
        let activation = Epoch::new(100);
        let spec = spec_with_gloas(Some(activation));

        assert_eq!(
            proposer_delay_at_epoch(&spec, BOUNDARY_TEST_DELAYS, activation - 1),
            (BOUNDARY_TEST_DELAYS.pre_gloas, "pre_gloas")
        );
        assert_eq!(
            proposer_delay_at_epoch(&spec, BOUNDARY_TEST_DELAYS, activation),
            (BOUNDARY_TEST_DELAYS.gloas, "gloas")
        );
    }

    #[test]
    fn proposer_delay_uses_pre_gloas_value_when_gloas_unscheduled() {
        let spec = spec_with_gloas(None);

        // Not zero-because-gloas-default: the pre-Gloas value must apply at any epoch.
        assert_eq!(
            proposer_delay_at_epoch(&spec, BOUNDARY_TEST_DELAYS, Epoch::new(100_000)),
            (BOUNDARY_TEST_DELAYS.pre_gloas, "pre_gloas")
        );
    }

    /// A zero on the fork-selected side must stay zero: the values are independent, with no
    /// fallback to the other side's nonzero value in either direction.
    #[test]
    fn proposer_delay_zero_on_the_selected_side_never_falls_back() {
        let activation = Epoch::new(100);
        let spec = spec_with_gloas(Some(activation));

        let only_pre_gloas = ProposerDelays {
            pre_gloas: Duration::from_millis(300),
            gloas: Duration::ZERO,
        };
        assert_eq!(
            proposer_delay_at_epoch(&spec, only_pre_gloas, activation),
            (Duration::ZERO, "gloas"),
            "a Gloas duty must not fall back to the pre-Gloas value"
        );

        let only_gloas = ProposerDelays {
            pre_gloas: Duration::ZERO,
            gloas: Duration::from_millis(700),
        };
        assert_eq!(
            proposer_delay_at_epoch(&spec, only_gloas, activation - 1),
            (Duration::ZERO, "pre_gloas"),
            "a pre-Gloas duty must not fall back to the Gloas value"
        );
    }

    /// Creates a test `VotingAssignments` with the given parameters.
    fn create_test_voting_assignments(
        attesting_validators: Vec<usize>,
        sync_validators_by_subnet: Vec<(usize, Vec<u64>)>,
    ) -> VotingAssignments {
        VotingAssignments {
            slot: Slot::new(100),
            attesting_validators: attesting_validators
                .into_iter()
                .map(ValidatorIndex)
                .collect(),
            attesting_committees: HashMap::new(),
            sync_validators_by_subnet: sync_validators_by_subnet
                .into_iter()
                .map(|(idx, subnets)| {
                    let position_counts =
                        subnets
                            .into_iter()
                            .fold(HashMap::new(), |mut counts, subnet_id| {
                                *counts.entry(SyncSubnetId::new(subnet_id)).or_insert(0) += 1;
                                counts
                            });
                    (ValidatorIndex(idx), position_counts)
                })
                .collect(),
        }
    }

    #[test]
    fn test_selection_proof_count_with_multi_subnet_validators() {
        // Create voting assignments with:
        // - Validators 1, 2 attesting
        // - Validator 3 in 1 subnet (contributes 1)
        // - Validator 4 in 3 subnets (contributes 3)
        // - Validator 5 in 2 subnets (contributes 2)
        let voting_assignments = create_test_voting_assignments(
            vec![1, 2],
            vec![(3, vec![0]), (4, vec![0, 1, 2]), (5, vec![0, 1])],
        );

        // All validators in committee
        let all_in_committee = |_: &ValidatorIndex| true;
        let count = voting_assignments.selection_proof_count_for_committee(all_in_committee);
        // 2 attesting + 1 + 3 + 2 sync = 8
        assert_eq!(count, 8);
    }

    #[test]
    fn test_selection_proof_count_with_filter() {
        let voting_assignments = create_test_voting_assignments(
            vec![1, 2, 3],
            vec![
                (4, vec![0, 1]),    // 2 subnets
                (5, vec![0, 1, 2]), // 3 subnets
            ],
        );

        // Only validators 1, 2, 4 are in the committee
        let in_committee = |idx: &ValidatorIndex| matches!(idx.0, 1 | 2 | 4);
        let count = voting_assignments.selection_proof_count_for_committee(in_committee);
        // 2 attesting (1, 2) + 2 sync subnets (validator 4) = 4
        assert_eq!(count, 4);
    }

    #[test]
    fn test_committee_message_count_with_multi_subnet_validators() {
        // Same setup as selection proof test, but counting should be flat
        let voting_assignments = create_test_voting_assignments(
            vec![1, 2],
            vec![
                (3, vec![0]),
                (4, vec![0, 1, 2]), // 3 subnets but counts as 1
                (5, vec![0, 1]),    // 2 subnets but counts as 1
            ],
        );

        let all_in_committee = |_: &ValidatorIndex| true;
        let count = voting_assignments.voting_message_count_for_committee(all_in_committee);
        // 2 attesting + 3 sync validators (flat) = 5
        assert_eq!(count, 5);
    }

    #[test]
    fn test_committee_message_count_with_filter() {
        let voting_assignments = create_test_voting_assignments(
            vec![1, 2, 3],
            vec![
                (4, vec![0, 1]),    // 2 subnets
                (5, vec![0, 1, 2]), // 3 subnets
            ],
        );

        // Only validators 1, 2, 4 are in the committee
        let in_committee = |idx: &ValidatorIndex| matches!(idx.0, 1 | 2 | 4);
        let count = voting_assignments.voting_message_count_for_committee(in_committee);
        // 2 attesting (1, 2) + 1 sync (validator 4) = 3
        assert_eq!(count, 3);
    }

    #[test]
    fn test_counting_difference_between_methods() {
        // Demonstrate the key difference between the two counting methods
        let voting_assignments = create_test_voting_assignments(
            vec![1], // 1 attesting validator
            vec![
                (2, vec![0, 1, 2, 3]), // Validator in 4 subnets
            ],
        );

        let all_in_committee = |_: &ValidatorIndex| true;

        // Selection proof: 1 + 4 = 5
        let selection_count =
            voting_assignments.selection_proof_count_for_committee(all_in_committee);
        assert_eq!(selection_count, 5);

        // Voting message: 1 + 1 = 2
        let message_count = voting_assignments.voting_message_count_for_committee(all_in_committee);
        assert_eq!(message_count, 2);

        // The difference highlights the counting patterns:
        // - Selection proofs need one proof per subnet per validator
        // - Voting messages need one message per validator regardless of subnets
    }

    #[test]
    fn test_position_multiplicity_does_not_inflate_boole_counts() {
        let voting_assignments = create_test_voting_assignments(vec![], vec![(1, vec![0, 0, 1])]);
        let all_in_committee = |_: &ValidatorIndex| true;

        assert_eq!(
            voting_assignments.selection_proof_count_for_committee(all_in_committee),
            2,
            "Boole selection-proof batching counts unique subnet keys"
        );
        assert_eq!(
            voting_assignments.voting_message_count_for_committee(all_in_committee),
            1,
            "voting-message batching counts the validator key once"
        );
        assert_eq!(
            voting_assignments.sync_validators_by_subnet[&ValidatorIndex(1)],
            HashMap::from([(SyncSubnetId::new(0), 2), (SyncSubnetId::new(1), 1)])
        );
    }

    #[test]
    fn test_overlapping_attesting_and_sync_validators() {
        // Validator can be both attesting and in sync committee
        let mut voting_assignments = create_test_voting_assignments(
            vec![1, 2], // Validators 1 and 2 attesting
            vec![
                (1, vec![0]),    // Validator 1 also in sync (1 subnet)
                (2, vec![0, 1]), // Validator 2 also in sync (2 subnets)
            ],
        );
        voting_assignments.attesting_validators = vec![ValidatorIndex(1), ValidatorIndex(2)];

        let all_in_committee = |_: &ValidatorIndex| true;

        // Selection proof: 2 attesting + (1 + 2) sync = 5
        let selection_count =
            voting_assignments.selection_proof_count_for_committee(all_in_committee);
        assert_eq!(selection_count, 5);

        // Voting message: 2 attesting + 2 sync = 4
        let message_count = voting_assignments.voting_message_count_for_committee(all_in_committee);
        assert_eq!(message_count, 4);
    }

    #[tokio::test]
    async fn test_validator_voting_assignments_watch_channel_waits_for_update() {
        // Test the watch channel behavior directly without creating a full AnchorValidatorStore
        let (tx, mut rx) = watch::channel::<Option<Arc<VotingAssignments>>>(None);

        // Start a task to wait for slot 5
        let wait_task = tokio::spawn(async move {
            loop {
                let current = rx.borrow().clone();
                if let Some(voting_assignments) = current
                    && voting_assignments.slot == Slot::new(5)
                {
                    return Ok::<_, ()>(voting_assignments);
                }
                // Wait for update
                if rx.changed().await.is_err() {
                    return Err(());
                }
            }
        });

        // Give the task time to start waiting
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

        // Update with voting assignments for slot 5
        let voting_assignments = VotingAssignments {
            slot: Slot::new(5),
            attesting_validators: vec![ValidatorIndex(1)],
            attesting_committees: HashMap::new(),
            sync_validators_by_subnet: HashMap::new(),
        };
        tx.send_replace(Some(Arc::new(voting_assignments)));

        // The wait task should now complete successfully
        let result = wait_task.await.unwrap();
        assert!(result.is_ok());
        let received = result.unwrap();
        assert_eq!(received.slot, Slot::new(5));
        assert_eq!(received.attesting_validators, vec![ValidatorIndex(1)]);
    }

    #[tokio::test]
    async fn test_validator_voting_assignments_errors_if_slot_passed() {
        // Test the watch channel behavior directly
        let (tx, rx) = watch::channel::<Option<Arc<VotingAssignments>>>(None);

        // Update with voting assignments for slot 10 (newer than what we'll request)
        let voting_assignments = VotingAssignments {
            slot: Slot::new(10),
            attesting_validators: vec![],
            attesting_committees: HashMap::new(),
            sync_validators_by_subnet: HashMap::new(),
        };
        tx.send_replace(Some(Arc::new(voting_assignments)));

        // Simulate requesting slot 5 (older than cached slot 10)
        let current = rx.borrow().clone();
        if let Some(voting_assignments) = current {
            if voting_assignments.slot > Slot::new(5) {
                // This simulates the error condition we'd return
                assert_eq!(voting_assignments.slot, Slot::new(10));
            } else {
                panic!("Should have newer slot cached");
            }
        } else {
            panic!("Should have voting assignments cached");
        }
    }

    /// Anchors that `get_attestation_due` flips from the pre-Gloas attestation deadline to the
    /// shorter Gloas one at the Gloas activation boundary.
    /// A LH bump that changes the fork-gating logic will surface here.
    #[test]
    fn attestation_due_switches_at_gloas_boundary() {
        use types::MainnetEthSpec;

        // Arrange
        let mut spec = ChainSpec::mainnet();
        let gloas_activation_epoch = Epoch::new(100);
        spec.gloas_fork_epoch = Some(gloas_activation_epoch);
        let first_gloas_slot = gloas_activation_epoch.start_slot(MainnetEthSpec::slots_per_epoch());
        let last_pre_gloas_slot = first_gloas_slot - 1;

        // Act
        let pre = spec.get_attestation_due::<MainnetEthSpec>(last_pre_gloas_slot);
        let post = spec.get_attestation_due::<MainnetEthSpec>(first_gloas_slot);

        // Assert
        assert_ne!(pre, post);
        assert_eq!(
            pre,
            spec.compute_slot_component_duration(spec.attestation_due_bps)
                .expect("mainnet attestation BPS should be valid"),
        );
        assert_eq!(
            post,
            spec.compute_slot_component_duration(spec.attestation_due_bps_gloas)
                .expect("mainnet Gloas attestation BPS should be valid"),
        );
    }

    // ==================== SlotVote accessor tests ====================

    /// Builds a non-trivial checkpoint so accessor tests can distinguish source from target and
    /// catch any accidental field swap in the `SlotVote` accessors.
    fn distinct_checkpoint(epoch: u64, root_byte: u8) -> Checkpoint {
        Checkpoint {
            epoch: Epoch::new(epoch),
            root: Hash256::repeat_byte(root_byte),
        }
    }

    /// `SlotVote::index()` is the load-bearing accessor for the `#1027` Gloas change: it must
    /// report `0` for the pre-Gloas `Base` variant (which carries no index) and the inner
    /// `attestation_data_index` for the `Gloas` variant. The remaining accessors must surface the
    /// inner `block_root`/`source`/`target` unchanged for both variants.
    #[test]
    fn slotvote_index_returns_zero_for_base_and_bn_index_for_gloas() {
        // Arrange: distinct field values per variant so a wrong accessor cannot accidentally pass.
        let base_block_root = Hash256::repeat_byte(0xAA);
        let base_source = distinct_checkpoint(1, 0x11);
        let base_target = distinct_checkpoint(2, 0x22);
        let base = SlotVote::Base(BeaconVote {
            block_root: base_block_root,
            source: base_source,
            target: base_target,
        });

        let gloas_block_root = Hash256::repeat_byte(0xBB);
        let gloas_source = distinct_checkpoint(3, 0x33);
        let gloas_target = distinct_checkpoint(4, 0x44);
        let gloas = SlotVote::Gloas(GloasBeaconVote {
            block_root: gloas_block_root,
            source: gloas_source,
            target: gloas_target,
            attestation_data_index: 1,
        });

        // Act + Assert: index() is the fork-tagged accessor.
        assert_eq!(
            base.index(),
            0,
            "Base carries no attestation index, so index() must report 0"
        );
        assert_eq!(
            gloas.index(),
            1,
            "Gloas must surface the inner attestation_data_index"
        );

        // Act + Assert: the remaining accessors must pass the inner fields straight through.
        assert_eq!(base.block_root(), base_block_root);
        assert_eq!(base.source(), base_source);
        assert_eq!(base.target(), base_target);

        assert_eq!(gloas.block_root(), gloas_block_root);
        assert_eq!(gloas.source(), gloas_source);
        assert_eq!(gloas.target(), gloas_target);
    }

    fn test_voting_context(seed: SlotVote) -> VotingContext {
        VotingContext {
            voting_assignments: Arc::new(create_test_voting_assignments(vec![], vec![])),
            vote: seed,
            same_slot_head_root: None,
            decided_votes: Default::default(),
        }
    }

    fn test_gloas_vote(root_byte: u8, index: u64) -> SlotVote {
        SlotVote::Gloas(GloasBeaconVote {
            block_root: Hash256::repeat_byte(root_byte),
            source: distinct_checkpoint(root_byte as u64, root_byte.wrapping_add(1)),
            target: distinct_checkpoint(root_byte as u64 + 1, root_byte.wrapping_add(2)),
            attestation_data_index: index,
        })
    }

    /// Verifies committee-local lookup: a committee with a recorded decision gets that vote, while
    /// a different undecided committee still falls back to the slot seed.
    #[test]
    fn voting_context_returns_committee_decision_or_seed() {
        let seed = test_gloas_vote(0x10, 0);
        let committee_a = CommitteeId([0xA1; 32]);
        let committee_b = CommitteeId([0xB2; 32]);
        let decided_a = test_gloas_vote(0x21, 1);
        let context = test_voting_context(seed.clone());

        assert_eq!(context.vote_for_committee(&committee_a), seed);
        context
            .remember_decided_vote(committee_a, decided_a.clone())
            .expect("first committee decision should be stored");

        assert_eq!(context.vote_for_committee(&committee_a), decided_a);
        assert_eq!(context.vote_for_committee(&committee_b), seed);
    }

    #[test]
    fn voting_context_accepts_repeated_identical_decision() {
        let committee_id = CommitteeId([0xA4; 32]);
        let first = test_gloas_vote(0x41, 1);
        let repeated = first.clone();
        let context = test_voting_context(test_gloas_vote(0x40, 0));

        context
            .remember_decided_vote(committee_id, first.clone())
            .expect("first decision should be stored");
        context
            .remember_decided_vote(committee_id, repeated)
            .expect("identical decision should be idempotent");

        let decided_votes = context.decided_votes.lock();
        assert_eq!(decided_votes.len(), 1);
        assert_eq!(decided_votes.get(&committee_id), Some(&first));
    }

    #[test]
    fn voting_context_rejects_conflicting_decision_and_keeps_first() {
        let committee_id = CommitteeId([0xA4; 32]);
        let first = test_gloas_vote(0x41, 1);
        let conflicting = test_gloas_vote(0x42, 0);
        let existing_decided_hash = first.qbft_hash();
        let new_decided_hash = conflicting.qbft_hash();
        let context = test_voting_context(test_gloas_vote(0x40, 0));

        context
            .remember_decided_vote(committee_id, first.clone())
            .expect("first decision should be stored");
        let error = context
            .remember_decided_vote(committee_id, conflicting)
            .expect_err("conflicting decision should be rejected");

        match error {
            SpecificError::CommitteeDecisionConflict {
                slot,
                committee_id: actual_committee_id,
                existing_decided_hash: actual_existing_hash,
                new_decided_hash: actual_new_hash,
            } => {
                assert_eq!(slot, Slot::new(100));
                assert_eq!(actual_committee_id, committee_id);
                assert_eq!(actual_existing_hash, existing_decided_hash);
                assert_eq!(actual_new_hash, new_decided_hash);
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let decided_votes = context.decided_votes.lock();
        assert_eq!(decided_votes.len(), 1);
        assert_eq!(decided_votes.get(&committee_id), Some(&first));
    }
}
