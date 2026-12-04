use std::collections::{HashMap, HashSet};

use libp2p::PeerId;
use ssv_types::{
    CommitteeId, Epoch, OperatorId, Slot,
    consensus::{QbftMessage, QbftMessageType},
    message::SignedSSVMessage,
    partial_sig::{PartialSignatureKind, PartialSignatureMessages},
};
use types::Hash256;

use crate::{FIRST_ROUND, ValidationFailure, message_counts::MessageCounts};
// duty_state.rs
//
// This file defines structures that help track and validate the consensus process.
// The main components are:
//  - DutyState: The top-level state tracker across operators and slots.
//  - OperatorState: The state for a specific operator over a range of slots.
//  - SignerState: The state of a signer at a particular slot, including message counts and proposal
//    data.

/// Maximum distinct `ProposerPreferences` signing roots accepted per
/// (`MessageId`, operator, `proposal_slot`).
///
/// A validator can legitimately sign several distinct roots for one `proposal_slot` when its
/// preference inputs change between emissions — chiefly a `dependent_root` shift under reorg (the
/// SIP-94 §5 re-emission trigger), and also `target_gas_limit` / `fee_recipient` config changes
/// across operator restarts. Per SIP-94 §7 the cap is policy headroom for a few realistic
/// reorg-driven corrections while bounding spam, not a safety/consensus bound. Both exceeding
/// the cap (`TooManyDistinctSigningRoots`) and repeating an already-recorded root
/// (`RelayedDuplicateMessage`) are Ignore, regardless of the propagation peer; rationale at the
/// enforcement site in `update_for_partial_signature`. Crate-visible so pipeline tests in
/// sibling modules reference the real value instead of hardcoding it.
pub(crate) const MAX_PROPOSER_PREFERENCES_DISTINCT_ROOTS: usize = 4;

/// Maximum distinct `BuilderRequestAuth` signing roots accepted per
/// (`MessageId`, operator, `proposal_slot`), and the raw entry bound of one `RequestAuth`
/// packet (a packet carries at most one entry per configured builder entry).
///
/// One root per configured builder entry: SIP-94 §5 caps configured entries at 8 per
/// validator (an SSV policy bound; the beacon-APIs wire container allows
/// `MAX_BUILDER_ENTRIES = 64` entries), and entries sharing `data` share a root. Unlike the
/// preferences cap above there is no re-emission headroom: auth roots are computed under a
/// chain-independent domain with no `dependent_root`, so honest re-triggers reproduce
/// byte-identical roots and a reorg never mints a new one. Budgeted separately from the
/// preferences roots per SIP-94 §7 (neither kind consumes the other); violations are
/// classified exactly like the preferences rules above, at the shared enforcement site in
/// `update_for_partial_signature`.
pub(crate) const MAX_REQUEST_AUTH_DISTINCT_ROOTS: usize = 8;

/// DutyState manages the state for duty validation across operators and slots
pub(crate) struct DutyState {
    /// Tracks the duty state for an operator
    operators: HashMap<OperatorId, OperatorState>,
    /// The number of slots for which state is stored (defines the size of the circular buffer)
    stored_slot_count: usize,
}

impl DutyState {
    /// Creates a new DutyState with the specified storage capacity
    pub(crate) fn new(stored_slot_count: usize) -> Self {
        Self {
            operators: HashMap::new(),
            stored_slot_count,
        }
    }

    /// Retrieves an existing OperatorState for the given signer or creates one if it doesn't exist.
    /// This ensures that every operator has an associated state tracking its consensus messages.
    pub(crate) fn get_or_create_operator(&mut self, signer: &OperatorId) -> &mut OperatorState {
        self.operators
            .entry(*signer)
            .or_insert_with(|| OperatorState::new(self.stored_slot_count))
    }

    #[cfg(test)]
    pub(crate) fn has_operators(&self) -> bool {
        !self.operators.is_empty()
    }

    /// Updates the duty state with new incoming messages.
    ///
    /// For each operator involved in the signed message, this method:
    /// - Retrieves or creates the operator's state,
    /// - And delegates the update to the operator's state.
    ///
    /// `received_from` is the peer that delivered the message, or `None` when this node
    /// published it.
    pub(crate) fn update_for_consensus_message(
        &mut self,
        signed_ssv_message: &SignedSSVMessage,
        consensus_message: &QbftMessage,
        received_from: Option<PeerId>,
    ) {
        let msg_slot = Slot::from(consensus_message.height);

        for signer in signed_ssv_message.operator_ids() {
            let operator_state = self.get_or_create_operator(signer);
            operator_state.update(
                signed_ssv_message,
                consensus_message,
                &msg_slot,
                received_from,
            );
        }
    }

    /// Updates the duty state with information about a partial signature message.
    /// This records the message type in the message counts for the signer at the given slot.
    ///
    /// `received_from` is the peer that delivered the message, or `None` when this node
    /// published it.
    pub(crate) fn update_for_partial_signature(
        &mut self,
        partial_signature_messages: &PartialSignatureMessages,
        signer: &OperatorId,
        received_from: Option<PeerId>,
    ) -> Result<(), ValidationFailure> {
        let operator_state = self.get_or_create_operator(signer);
        let message_slot = partial_signature_messages.slot;

        // Get or create a signer state for this slot
        let signer_state = match operator_state.get_signer_state_mut(&message_slot) {
            Some(existing_state) => existing_state,
            _ => {
                // Create a new signer state
                let new_signer_state = SignerState::new(message_slot, FIRST_ROUND);
                operator_state.set_signer_state(&message_slot, new_signer_state)
            }
        };

        // ProposerPreferences/RequestAuth per-slot signing-root dedup (not the shared
        // pre_consensus counter): the envelope slot is the duty's proposal_slot, and a validator
        // may sign several distinct roots for one proposal_slot per kind (preference inputs
        // change between emissions, chiefly a dependent_root shift under reorg; one auth root
        // per configured builder entry). Distinct roots are tracked per
        // (MessageId, operator, proposal_slot, kind), each kind under its own cap (SIP-94 §7:
        // budgets are tracked per partial-signature kind; neither consumes the other). A
        // ProposerPreferences packet always reaches here with one entry; a RequestAuth packet
        // may carry several, and all of its new roots are recorded together or not at all.
        let kind = partial_signature_messages.kind;
        if let Some((seen_roots, cap)) = signer_state.root_budget(kind) {
            if partial_signature_messages.messages.is_empty() {
                return Err(ValidationFailure::NoPartialSignatureMessages);
            }
            // The packet's distinct roots not yet recorded for this key. A RequestAuth packet
            // may carry several entries (one per configured builder entry); a repeated root
            // within the packet counts once, and a root already recorded costs nothing.
            let new_roots: HashSet<Hash256> = partial_signature_messages
                .messages
                .iter()
                .map(|message| message.signing_root)
                .filter(|root| !seen_roots.contains(root))
                .collect();
            // A packet adding no new root is IGNORE regardless of the propagation peer
            // (SIP-94 §7): an honest retry or restart can repeat accepted roots after the
            // recipient's gossip duplicate cache expires, so repetition does not prove peer
            // fault. Membership is checked before capacity so a recorded root stays IGNORE
            // even when the set is full.
            if new_roots.is_empty() {
                return Err(ValidationFailure::RelayedDuplicateMessage {
                    got: format!("{kind:?} roots all recorded"),
                });
            }
            // The whole packet is admitted or ignored: an over-budget packet records nothing,
            // so it never consumes part of the budget.
            let recorded = seen_roots.len();
            let added = new_roots.len();
            if recorded + added > cap {
                return Err(ValidationFailure::TooManyDistinctSigningRoots {
                    got: format!(
                        "{kind:?} {recorded} recorded plus {added} new distinct roots exceed cap {cap}"
                    ),
                });
            }
            seen_roots.extend(new_roots);
        }

        // Record the partial signature (only once)
        signer_state.record(received_from, |counts| {
            counts.record_partial_signature(partial_signature_messages.kind)
        });

        Ok(())
    }

    /// Returns true if all operators within the map have a `max_slot` lower than `now -
    /// stored_slot_count`. This indicates that there has been no relevant activity for this duty
    /// recently and no relevant information is lost if this is dropped.
    pub(crate) fn outdated(&self, current_slot: Slot) -> bool {
        let earliest_relevant_slot =
            current_slot.saturating_sub(Slot::from(self.stored_slot_count));
        self.operators
            .values()
            .all(|operator_state| operator_state.max_slot < earliest_relevant_slot)
    }
}

/// Tracks the state for a specific operator across multiple slots.
///
/// This structure uses a fixed-size vector as a circular buffer to store the state
/// (SignerState) for different slots.
#[derive(Clone)]
pub struct OperatorState {
    /// A circular buffer (vector) where each index holds an Option<SignerState> for a slot.
    state: Vec<Option<SignerState>>,
    /// The highest slot number that has been processed for this operator.
    max_slot: Slot,
}

impl OperatorState {
    /// Initializes a new OperatorState with a circular buffer sized according to stored_slot_count.
    fn new(stored_slot_count: usize) -> Self {
        Self {
            state: vec![None; stored_slot_count],
            max_slot: Slot::new(0),
        }
    }

    /// Retrieves the maximum slot number processed for this operator.
    pub(crate) fn max_slot(&self) -> Slot {
        self.max_slot
    }

    /// Counts the duties recorded for `epoch` by probing the ring at each of the epoch's slots.
    ///
    /// The ring holds exactly one occupied entry per counted duty slot, so occupancy is an
    /// exact per-epoch count (SIP-94 §7 retention) as long as the ring spans the role's whole
    /// message acceptance window; `stored_slot_count` owns that sizing guarantee.
    pub(crate) fn get_duty_count(&self, epoch: Epoch, slots_per_epoch: u64) -> u64 {
        epoch
            .slot_iter(slots_per_epoch)
            .filter(|slot| self.get_signer_state(slot).is_some())
            .count() as u64
    }

    /// Retrieves a mutable SignerState reference for a given slot.
    pub(crate) fn get_signer_state_mut(&mut self, slot: &Slot) -> Option<&mut SignerState> {
        let len = self.state.len();
        self.state[slot.as_usize() % len]
            .as_mut()
            .filter(|s| s.slot == *slot)
    }

    /// Retrieves a SignerState reference for a given slot.
    pub(crate) fn get_signer_state(&self, slot: &Slot) -> Option<&SignerState> {
        let len = self.state.len();
        self.state[slot.as_usize() % len]
            .as_ref()
            .filter(|s| s.slot == *slot)
    }

    /// Returns true if we have not seen a message for a duty in `slot` yet.
    pub(crate) fn is_first_message_for_duty(&self, slot: Slot) -> bool {
        self.get_signer_state(&slot).is_none()
    }

    /// Updates the SignerState for the given slot.
    ///
    /// If a state already exists and the incoming consensus round is higher,
    /// it replaces the state with a new one. Otherwise, it creates a new state
    /// if none exists for that slot.
    ///
    /// A single-signer message for a round below the state's round is not recorded, because
    /// the state counts the signer's messages for its current round only. Validation stops
    /// such a message from a peer before it gets here (`RoundAlreadyAdvanced`), but this node's
    /// own messages are recorded without validation and can be recorded out of order.
    fn update(
        &mut self,
        signed_ssv_message: &SignedSSVMessage,
        consensus_message: &QbftMessage,
        msg_slot: &Slot,
        received_from: Option<PeerId>,
    ) {
        let maybe_signer_state = self.get_signer_state_mut(msg_slot);

        let signer_state = if let Some(signer_state) = maybe_signer_state {
            if consensus_message.round > signer_state.round {
                let signer_state = SignerState::new(*msg_slot, consensus_message.round);
                self.set_signer_state(msg_slot, signer_state)
            } else if consensus_message.round < signer_state.round
                && signed_ssv_message.operator_ids().len() == 1
            {
                return;
            } else {
                signer_state
            }
        } else {
            let signer_state = SignerState::new(*msg_slot, consensus_message.round);
            self.set_signer_state(msg_slot, signer_state)
        };

        signer_state.update(signed_ssv_message, consensus_message, received_from);
    }

    /// Sets the SignerState for a slot (first message or round change alike) and updates
    /// tracking for the maximum slot.
    ///
    /// - Inserts the signer state into the circular buffer.
    /// - Updates `max_slot` if the new slot is higher.
    fn set_signer_state(&mut self, msg_slot: &Slot, signer_state: SignerState) -> &mut SignerState {
        let index = msg_slot.as_usize() % self.state.len();
        self.state[index] = Some(signer_state);

        if msg_slot > &self.max_slot {
            self.max_slot = *msg_slot;
        }

        self.state[index].as_mut().unwrap()
    }
}

/// SignerState represents the state of a signer for a specific slot.
///
/// This structure tracks details of consensus processing for a given slot,
/// including the consensus round, counts of messages received, any proposal data,
/// and which committee signers have been observed to prevent duplicate processing.
#[derive(Debug, Clone)]
pub(crate) struct SignerState {
    /// The specific slot for which this state is maintained.
    slot: Slot,
    /// The consensus round number associated with this slot.
    pub(crate) round: u64,
    /// Records the count of each type of message accepted for this signer, whichever peer
    /// delivered it and including the messages this node published itself.
    pub(crate) message_counts: MessageCounts,
    /// The same counts split by the peer that delivered each accepted message. A repeat from
    /// the peer that delivered the accepted message is that peer's fault; a repeat from any
    /// other peer is not evidence against that peer. The check compares message type, not
    /// content, and runs before the signature is verified, so the repeat may be a relay of the
    /// accepted message or a different message of the same type. Boxed and lazily allocated
    /// so that an empty ring entry pays one pointer. At most one entry per counter, because
    /// `message_counts` admits one message per counter.
    peer_counts: Option<Box<PeerCounts>>,
    /// Holds the hash of the proposal data, if a proposal was received.
    pub(crate) proposal_hash: Option<[u8; 32]>,
    /// A set of CommitteeIds indicating which committees have already been seen.
    seen_signers: HashSet<CommitteeId>,
    /// Accepted signing roots for the root-budgeted kinds, boxed and lazily allocated on the
    /// first such packet: every role's ring entries share this struct, but only
    /// `Role::ProposerPreferences` messages can ever populate it
    /// (`partial_signature_type_matches_role`), so the other roles pay one pointer instead of
    /// two inline sets.
    root_budgets: Option<Box<SigningRootBudgets>>,
}

/// Counts of accepted messages per delivering peer, see `SignerState::peer_counts`.
#[derive(Debug, Clone, Default)]
struct PeerCounts(Vec<(PeerId, MessageCounts)>);

/// Per-kind distinct-signing-root sets for the root-budgeted partial-signature kinds. The
/// verdict for a repeat is peer-agnostic Ignore (SIP-94 §7), so membership is all that is
/// tracked. The kinds are budgeted independently per SIP-94 §7: neither consumes the other.
#[derive(Debug, Clone, Default)]
struct SigningRootBudgets {
    preferences: HashSet<Hash256>,
    request_auth: HashSet<Hash256>,
}

impl SignerState {
    /// Creates a new SignerState for a given slot and round.
    pub fn new(slot: Slot, round: u64) -> Self {
        Self {
            slot,
            round,
            message_counts: MessageCounts::default(),
            peer_counts: None,
            proposal_hash: None,
            seen_signers: HashSet::new(),
            root_budgets: None,
        }
    }

    /// The counts of messages accepted for this signer from `peer`.
    fn counts_from(&self, peer: &PeerId) -> MessageCounts {
        self.peer_counts
            .as_ref()
            .and_then(|peers| peers.0.iter().find(|(from, _)| from == peer))
            .map(|(_, counts)| *counts)
            .unwrap_or_default()
    }

    /// Applies `record` to the counts for all peers and, when a peer delivered the message, to
    /// that peer's counts. `received_from` is `None` for a message this node published.
    fn record(&mut self, received_from: Option<PeerId>, record: impl Fn(&mut MessageCounts)) {
        record(&mut self.message_counts);

        let Some(peer) = received_from else {
            return;
        };
        let mut counts = self.counts_from(&peer);
        record(&mut counts);
        // Messages that no counter tracks leave no per-peer entry.
        if counts == MessageCounts::default() {
            return;
        }
        let peers = &mut self.peer_counts.get_or_insert_default().0;
        match peers.iter_mut().find(|(from, _)| *from == peer) {
            Some((_, existing)) => *existing = counts,
            None => {
                // One peer usually delivers everything counted for a signer, so do not let
                // the first entry allocate room for four.
                peers.reserve_exact(1);
                peers.push((peer, counts));
            }
        }
    }

    /// Rule: expect at most 1 proposal, 1 prepare, 1 commit and 1 round change per round.
    ///
    /// A repeat from the peer that delivered the first copy is `DuplicatedMessage` (Reject).
    /// A repeat from any other peer is `RelayedDuplicateMessage` (Ignore).
    pub(crate) fn validate_consensus_message_limits(
        &self,
        signed_ssv_message: &SignedSSVMessage,
        msg_type: QbftMessageType,
        received_from: &PeerId,
    ) -> Result<(), ValidationFailure> {
        let from_peer = self.counts_from(received_from);
        if let Some(kind) = from_peer.consensus_limit_reached(signed_ssv_message, msg_type) {
            return Err(ValidationFailure::DuplicatedMessage {
                got: format!("{kind}, having {from_peer:?}"),
            });
        }
        if let Some(kind) = self
            .message_counts
            .consensus_limit_reached(signed_ssv_message, msg_type)
        {
            return Err(ValidationFailure::RelayedDuplicateMessage {
                got: format!("{kind}, having {:?}", self.message_counts),
            });
        }
        Ok(())
    }

    /// Rule: expect at most 1 pre-consensus and 1 post-consensus partial signature message.
    ///
    /// A repeat from the peer that delivered the first copy is
    /// `InvalidPartialSignatureTypeCount` (Reject). A repeat from any other peer is
    /// `RelayedDuplicateMessage` (Ignore).
    pub(crate) fn validate_partial_signature_limits(
        &self,
        kind: PartialSignatureKind,
        received_from: &PeerId,
    ) -> Result<(), ValidationFailure> {
        let from_peer = self.counts_from(received_from);
        if let Some(phase) = from_peer.partial_signature_limit_reached(kind) {
            return Err(ValidationFailure::InvalidPartialSignatureTypeCount {
                got: format!("{phase}, having {from_peer:?}"),
            });
        }
        if let Some(phase) = self.message_counts.partial_signature_limit_reached(kind) {
            return Err(ValidationFailure::RelayedDuplicateMessage {
                got: format!("{phase}, having {:?}", self.message_counts),
            });
        }
        Ok(())
    }

    /// Per-kind distinct-signing-root budget (set, cap) for the two `Role::ProposerPreferences`
    /// kinds; `None` for kinds tracked via the shared `message_counts` counters. Allocates the
    /// backing store on first use, so signer states for other roles never pay for it.
    fn root_budget(
        &mut self,
        kind: PartialSignatureKind,
    ) -> Option<(&mut HashSet<Hash256>, usize)> {
        match kind {
            PartialSignatureKind::ProposerPreferences => Some((
                &mut self.root_budgets.get_or_insert_default().preferences,
                MAX_PROPOSER_PREFERENCES_DISTINCT_ROOTS,
            )),
            PartialSignatureKind::RequestAuth => Some((
                &mut self.root_budgets.get_or_insert_default().request_auth,
                MAX_REQUEST_AUTH_DISTINCT_ROOTS,
            )),
            // Counter-tracked kinds (the shared caps in `MessageCounts`). Exhaustive so a new
            // kind forces an explicit budgeting decision here; a wildcard would let a future
            // kind bypass the counters via its `message_counts` no-op arm while silently
            // getting no root budget either.
            PartialSignatureKind::PostConsensus
            | PartialSignatureKind::RandaoPartialSig
            | PartialSignatureKind::SelectionProofPartialSig
            | PartialSignatureKind::ContributionProofs
            | PartialSignatureKind::ValidatorRegistration
            | PartialSignatureKind::VoluntaryExit
            | PartialSignatureKind::AggregatorCommitteePartialSig
            | PartialSignatureKind::PTCAttester => None,
        }
    }

    /// Checks whether the signers (as represented by operator IDs) have been seen before.
    ///
    /// This helps prevent processing duplicate messages from the same committee.
    pub(crate) fn has_seen_signers(&self, operators: &[OperatorId]) -> bool {
        self.seen_signers.contains(&operators.into())
    }

    /// Updates the SignerState with a new consensus message.
    ///
    /// - If the message is a proposal (and contains full data), it stores the hashed data.
    /// - If multiple operator IDs are present, it records the committee as seen.
    /// - Updates the message counts based on the message type.
    fn update(
        &mut self,
        signed_ssv_message: &SignedSSVMessage,
        consensus_message: &QbftMessage,
        received_from: Option<PeerId>,
    ) {
        if !signed_ssv_message.full_data().is_empty()
            && consensus_message.qbft_message_type == QbftMessageType::Proposal
        {
            // We verified that the proposal data matches the root.
            self.proposal_hash = Some(*consensus_message.root);
        }

        if signed_ssv_message.operator_ids().len() > 1 {
            self.seen_signers
                .insert(signed_ssv_message.operator_ids().into());
        }

        self.record(received_from, |counts| {
            counts.record_consensus_message(
                consensus_message.qbft_message_type,
                signed_ssv_message.operator_ids().len(),
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use bls::Signature;
    use ssv_types::{
        OperatorId, Slot, ValidatorIndex, VariableList, consensus::QbftMessageType, msgid::Role,
        partial_sig::PartialSignatureMessage,
    };

    use super::*;
    use crate::{
        MessageAcceptance, hash_data,
        tests::{QbftMessageBuilder, create_signed_consensus_message, test_peer},
    };

    #[test]
    fn test_duty_state_update() {
        let mut duty_state = DutyState::new(10);

        let mut qbft_message =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Proposal).build();

        let operator_id = OperatorId(1);

        let full_data = vec![1, 2, 3];
        *qbft_message.root = hash_data(&full_data);
        let signed_ssv_message = create_signed_consensus_message(
            qbft_message.clone(),
            vec![operator_id],
            full_data.clone(),
            vec![],
        );

        // Update the duty state
        duty_state.update_for_consensus_message(
            &signed_ssv_message,
            &qbft_message,
            Some(test_peer()),
        );

        // Retrieve the operator state
        let operator_state = duty_state.get_or_create_operator(&operator_id);
        let slot = Slot::from(qbft_message.height);

        // Get the signer state for the slot
        if let Some(signer_state) = operator_state.get_signer_state(&slot) {
            // // Verify that the proposal data was correctly stored
            assert_eq!(
                signer_state.proposal_hash,
                Some(hash_data(&full_data)),
                "Proposal data should match the hashed full data"
            );

            // Verify message counts were updated
            assert_eq!(
                signer_state.message_counts.proposal, 1,
                "Message count for Proposal should be 1"
            );
        } else {
            panic!("SignerState should exist for the slot");
        }
    }

    #[test]
    fn test_decided_message_not_counted() {
        let mut duty_state = DutyState::new(10);

        // Create a commit message with a single signer (should be counted)
        let single_signer_commit =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit).build();

        let operator_id = OperatorId(1);

        let signed_single_signer = create_signed_consensus_message(
            single_signer_commit.clone(),
            vec![operator_id],
            vec![],
            vec![],
        );

        // Update duty state with single-signer commit
        duty_state.update_for_consensus_message(
            &signed_single_signer,
            &single_signer_commit,
            Some(test_peer()),
        );

        // Create a commit message with multiple signers (decided message, should NOT be counted)
        let multi_signer_commit =
            QbftMessageBuilder::new(Role::Committee, QbftMessageType::Commit).build();

        let signed_multi_signer = create_signed_consensus_message(
            multi_signer_commit.clone(),
            vec![OperatorId(1), OperatorId(2), OperatorId(3)],
            vec![],
            vec![],
        );

        // Update duty state with multi-signer commit
        duty_state.update_for_consensus_message(
            &signed_multi_signer,
            &multi_signer_commit,
            Some(test_peer()),
        );

        // Retrieve the operator state
        let operator_state = duty_state.get_or_create_operator(&operator_id);
        let slot = Slot::from(single_signer_commit.height);

        // Get the signer state for the slot
        if let Some(signer_state) = operator_state.get_signer_state(&slot) {
            // Verify commit count is 1 (only the single-signer message was counted)
            assert_eq!(
                signer_state.message_counts.commit, 1,
                "Commit count should be 1 (only single-signer commit should be counted)"
            );
        } else {
            panic!("SignerState should exist for the slot");
        }
    }

    /// Slots per epoch used by the ring-derived duty-count tests.
    const SLOTS_PER_EPOCH: u64 = 32;

    /// Role-8 (`ProposerPreferences`) ring size via the production selector, so these tests
    /// cannot drift from the sizing `get_duty_count`'s exactness depends on. Mainnet-shaped
    /// params give `(1 + min_seed_lookahead) * spe + 2 * spe = 128`, four concurrent epochs.
    fn role_8_ring() -> usize {
        crate::stored_slot_count(
            Role::ProposerPreferences,
            SLOTS_PER_EPOCH,
            &crate::tests::spec_with_gloas(None),
        )
    }

    /// Records a duty for `operator_id` at `slot` by feeding a consensus message through the
    /// production update path.
    fn record_duty_at_slot(duty_state: &mut DutyState, operator_id: OperatorId, slot: Slot) {
        let qbft_message =
            QbftMessageBuilder::new(Role::ProposerPreferences, QbftMessageType::Proposal)
                .with_height(slot.as_u64())
                .build();
        let signed_ssv_message = create_signed_consensus_message(
            qbft_message.clone(),
            vec![operator_id],
            vec![],
            vec![],
        );
        duty_state.update_for_consensus_message(
            &signed_ssv_message,
            &qbft_message,
            Some(test_peer()),
        );
    }

    #[test]
    fn test_duty_counts_survive_later_epoch_acceptance() {
        // Ring-derived counts must stay exact for EVERY epoch still inside the acceptance
        // window, not just the newest one. The deleted two-bucket counters pinned only
        // (max_epoch, max_epoch - 1): accepting an E+2 message advanced max_epoch to E+2,
        // relabeling E's count as E+1's and zeroing reads for E.
        let mut duty_state = DutyState::new(role_8_ring());
        let operator_id = OperatorId(1);
        let epoch = Epoch::new(10); // slots 320..=351

        // 3 duties in E, 2 in E+1, then 1 in E+2 (the later-epoch acceptance).
        let epoch_start = epoch.start_slot(SLOTS_PER_EPOCH);
        for offset in [0, 7, 31] {
            record_duty_at_slot(&mut duty_state, operator_id, epoch_start + offset);
        }
        let next_epoch_start = (epoch + 1).start_slot(SLOTS_PER_EPOCH);
        for offset in [3, 20] {
            record_duty_at_slot(&mut duty_state, operator_id, next_epoch_start + offset);
        }
        record_duty_at_slot(
            &mut duty_state,
            operator_id,
            (epoch + 2).start_slot(SLOTS_PER_EPOCH) + 5,
        );

        let operator_state = duty_state.get_or_create_operator(&operator_id);

        // E's count survives the E+2 acceptance (the old bucket code returned 0 for E here).
        assert_eq!(
            operator_state.get_duty_count(epoch, SLOTS_PER_EPOCH),
            3,
            "epoch E count must survive acceptance of a later-epoch message"
        );
        assert_eq!(
            operator_state.get_duty_count(epoch + 1, SLOTS_PER_EPOCH),
            2,
            "epoch E+1 count should be exact"
        );
        assert_eq!(
            operator_state.get_duty_count(epoch + 2, SLOTS_PER_EPOCH),
            1,
            "epoch E+2 count should be exact"
        );
        assert_eq!(
            operator_state.get_duty_count(epoch - 1, SLOTS_PER_EPOCH),
            0,
            "epoch E-1 has no recorded duties"
        );
        assert_eq!(
            operator_state.get_duty_count(epoch + 3, SLOTS_PER_EPOCH),
            0,
            "epoch E+3 has no recorded duties"
        );
    }

    #[test]
    fn test_duty_counts_not_conflated_across_older_epochs() {
        // Duties arriving for epochs older than the newest-seen one must be attributed to
        // their own epochs. The deleted counters' Ordering::Less arm lumped every epoch below
        // max_epoch into the single prev bucket: with max_epoch at E+2, the 2 duties in E and
        // 3 in E+1 below would all read as 5 for E+1 and 0 for E.
        let mut duty_state = DutyState::new(role_8_ring());
        let operator_id = OperatorId(1);
        let epoch = Epoch::new(10);

        // 1 duty in E+2 first, so the newest-seen epoch sits two ahead of the others.
        record_duty_at_slot(
            &mut duty_state,
            operator_id,
            (epoch + 2).start_slot(SLOTS_PER_EPOCH) + 5,
        );
        // Then 2 duties in E and 3 in E+1.
        let epoch_start = epoch.start_slot(SLOTS_PER_EPOCH);
        for offset in [1, 30] {
            record_duty_at_slot(&mut duty_state, operator_id, epoch_start + offset);
        }
        let next_epoch_start = (epoch + 1).start_slot(SLOTS_PER_EPOCH);
        for offset in [0, 11, 31] {
            record_duty_at_slot(&mut duty_state, operator_id, next_epoch_start + offset);
        }

        let operator_state = duty_state.get_or_create_operator(&operator_id);

        assert_eq!(
            operator_state.get_duty_count(epoch, SLOTS_PER_EPOCH),
            2,
            "epoch E count must not be conflated into a shared older-epoch bucket"
        );
        assert_eq!(
            operator_state.get_duty_count(epoch + 1, SLOTS_PER_EPOCH),
            3,
            "epoch E+1 count must not absorb epoch E's duties"
        );
        assert_eq!(
            operator_state.get_duty_count(epoch + 2, SLOTS_PER_EPOCH),
            1,
            "epoch E+2 count should be exact"
        );
    }

    #[test]
    fn test_duty_counts_ignore_aliased_ring_entries() {
        // The ring is modulo-indexed, so slots exactly `ring size` apart share an index. An
        // occupied index only counts toward the epoch of the slot actually stored there:
        // probing must check the stored slot, not raw index occupancy, or a stale entry left
        // behind by an evicted epoch would be counted into a live epoch.
        let mut duty_state = DutyState::new(role_8_ring());
        let operator_id = OperatorId(1);

        // One duty at slot 325 (epoch 10, offset 5), ring index 325 % 128 = 69.
        record_duty_at_slot(
            &mut duty_state,
            operator_id,
            Epoch::new(10).start_slot(SLOTS_PER_EPOCH) + 5,
        );

        let operator_state = duty_state.get_or_create_operator(&operator_id);

        // Epoch 14 spans slots 448..=479, whose ring indices 64..=95 include index 69 (via
        // slot 453). The entry stored there belongs to slot 325, so it must not be counted.
        assert_eq!(
            operator_state.get_duty_count(Epoch::new(14), SLOTS_PER_EPOCH),
            0,
            "an aliased ring entry from another epoch's slot must not be counted"
        );
        // Self-check: the same entry still counts toward its own epoch.
        assert_eq!(
            operator_state.get_duty_count(Epoch::new(10), SLOTS_PER_EPOCH),
            1,
            "the recorded duty must count toward the epoch of its stored slot"
        );
    }

    // ==================== Peer-aware repeat verdicts ====================
    //
    // A repeat of a counted message type is the delivering peer's fault only if that same peer
    // delivered the accepted message (Reject). From any other peer it is not evidence against
    // that peer (Ignore): it may be a relay of the accepted message or a different message of the
    // same type. The same holds for a repeat of a message this node published itself, which is
    // recorded with no peer.

    /// The signer whose messages the repeat-verdict tests record.
    const SIGNER: OperatorId = OperatorId(1);
    /// Signers of a decided (multi-signer) commit: a quorum of a four-operator committee.
    const DECIDED_SIGNERS: [OperatorId; 3] = [OperatorId(1), OperatorId(2), OperatorId(3)];
    /// The duty slot of every message in the repeat-verdict tests.
    const DUTY_SLOT: Slot = Slot::new(1);
    /// Ring size of the repeat-verdict duty states. Any size works, they hold one slot.
    const RING_SIZE: usize = 10;
    /// The four consensus message types, each with its own per-round counter.
    const CONSENSUS_TYPES: [QbftMessageType; 4] = [
        QbftMessageType::Proposal,
        QbftMessageType::Prepare,
        QbftMessageType::Commit,
        QbftMessageType::RoundChange,
    ];
    /// One pre-consensus kind and the post-consensus kind, each with its own counter.
    const COUNTED_PARTIAL_KINDS: [PartialSignatureKind; 2] = [
        PartialSignatureKind::RandaoPartialSig,
        PartialSignatureKind::PostConsensus,
    ];
    /// More own publishes of one type than a `u8` counter can hold.
    const OWN_PUBLISH_COUNT: usize = 300;

    /// A consensus message as the production update and limit paths take it.
    type ConsensusMessage = (SignedSSVMessage, QbftMessage);

    /// Builds a `Role::Committee` message of `msg_type` for `DUTY_SLOT` in `round`, signed by
    /// `signers`.
    fn consensus_message(
        msg_type: QbftMessageType,
        round: u64,
        signers: &[OperatorId],
    ) -> ConsensusMessage {
        let qbft_message = QbftMessageBuilder::new(Role::Committee, msg_type)
            .with_height(DUTY_SLOT.as_u64())
            .with_round(round)
            .build();
        let signed_ssv_message =
            create_signed_consensus_message(qbft_message.clone(), signers.to_vec(), vec![], vec![]);
        (signed_ssv_message, qbft_message)
    }

    /// Builds a one-entry partial signature packet of `kind` from `SIGNER` for `DUTY_SLOT`.
    fn partial_signature_messages(kind: PartialSignatureKind) -> PartialSignatureMessages {
        PartialSignatureMessages {
            kind,
            slot: DUTY_SLOT,
            messages: VariableList::new(vec![PartialSignatureMessage {
                partial_signature: Signature::empty(),
                signing_root: Hash256::ZERO,
                signer: SIGNER,
                validator_index: ValidatorIndex(0),
            }])
            .expect("one partial signature should fit"),
        }
    }

    /// `signer`'s state for `DUTY_SLOT`, which every recorded message leaves behind.
    fn signer_state(duty_state: &mut DutyState, signer: OperatorId) -> &SignerState {
        duty_state
            .get_or_create_operator(&signer)
            .get_signer_state(&DUTY_SLOT)
            .expect("a recorded message leaves a signer state for its slot")
    }

    /// Records `message` as accepted from `received_from`, `None` being an own publish.
    fn record_consensus(
        duty_state: &mut DutyState,
        (signed_ssv_message, qbft_message): &ConsensusMessage,
        received_from: Option<PeerId>,
    ) {
        duty_state.update_for_consensus_message(signed_ssv_message, qbft_message, received_from);
    }

    /// Records a packet of `kind` from `SIGNER` as accepted from `received_from`, `None` being
    /// an own publish.
    fn record_partial_signature(
        duty_state: &mut DutyState,
        kind: PartialSignatureKind,
        received_from: Option<PeerId>,
    ) {
        duty_state
            .update_for_partial_signature(&partial_signature_messages(kind), &SIGNER, received_from)
            .expect("a counted kind is recorded unconditionally");
    }

    /// The limit verdict for `peer` delivering `message`, read from `SIGNER`'s state.
    fn consensus_limit_verdict(
        duty_state: &mut DutyState,
        (signed_ssv_message, qbft_message): &ConsensusMessage,
        peer: &PeerId,
    ) -> Result<(), ValidationFailure> {
        signer_state(duty_state, SIGNER).validate_consensus_message_limits(
            signed_ssv_message,
            qbft_message.qbft_message_type,
            peer,
        )
    }

    /// The limit verdict for `peer` delivering a packet of `kind`, read from `SIGNER`'s state.
    fn partial_signature_limit_verdict(
        duty_state: &mut DutyState,
        kind: PartialSignatureKind,
        peer: &PeerId,
    ) -> Result<(), ValidationFailure> {
        signer_state(duty_state, SIGNER).validate_partial_signature_limits(kind, peer)
    }

    /// Asserts that `verdict` is a failure accepted by `is_expected` and classified as
    /// `acceptance` for gossip.
    fn assert_repeat_verdict(
        verdict: Result<(), ValidationFailure>,
        is_expected: impl Fn(&ValidationFailure) -> bool,
        acceptance: MessageAcceptance,
        context: &str,
    ) {
        let failure = verdict.expect_err(context);
        assert!(is_expected(&failure), "{context}: got {failure:?}");
        assert_eq!(
            MessageAcceptance::from(&failure),
            acceptance,
            "{context}: wrong gossip verdict for {failure:?}"
        );
    }

    /// A consensus repeat that is the delivering peer's fault: `DuplicatedMessage`, Reject.
    fn assert_duplicated_message(verdict: Result<(), ValidationFailure>, context: &str) {
        assert_repeat_verdict(
            verdict,
            |failure| matches!(failure, ValidationFailure::DuplicatedMessage { .. }),
            MessageAcceptance::Reject,
            context,
        );
    }

    /// A partial signature repeat that is the delivering peer's fault:
    /// `InvalidPartialSignatureTypeCount`, Reject.
    fn assert_invalid_partial_signature_type_count(
        verdict: Result<(), ValidationFailure>,
        context: &str,
    ) {
        assert_repeat_verdict(
            verdict,
            |failure| {
                matches!(
                    failure,
                    ValidationFailure::InvalidPartialSignatureTypeCount { .. }
                )
            },
            MessageAcceptance::Reject,
            context,
        );
    }

    /// A repeat that is not the delivering peer's fault: `RelayedDuplicateMessage`, Ignore.
    fn assert_relayed_duplicate(verdict: Result<(), ValidationFailure>, context: &str) {
        assert_repeat_verdict(
            verdict,
            |failure| matches!(failure, ValidationFailure::RelayedDuplicateMessage { .. }),
            MessageAcceptance::Ignore,
            context,
        );
    }

    #[test]
    fn test_consensus_repeat_rejected_for_delivering_peer_and_ignored_for_other_peer() {
        for msg_type in CONSENSUS_TYPES {
            // Arrange: `peer_a` delivered the accepted copy.
            let mut duty_state = DutyState::new(RING_SIZE);
            let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
            let message = consensus_message(msg_type, FIRST_ROUND, &[SIGNER]);
            record_consensus(&mut duty_state, &message, Some(peer_a));

            // Act
            let from_delivering_peer = consensus_limit_verdict(&mut duty_state, &message, &peer_a);
            let from_other_peer = consensus_limit_verdict(&mut duty_state, &message, &peer_b);

            // Assert: only the peer that delivered the first copy is at fault for the repeat.
            assert_duplicated_message(
                from_delivering_peer,
                &format!("{msg_type:?} repeated by the peer that delivered it"),
            );
            assert_relayed_duplicate(
                from_other_peer,
                &format!("{msg_type:?} relayed by another peer"),
            );
        }
    }

    #[test]
    fn test_consensus_limit_counts_each_message_type_separately() {
        for (recorded, other) in [
            (QbftMessageType::Proposal, QbftMessageType::Prepare),
            (QbftMessageType::Prepare, QbftMessageType::Commit),
            (QbftMessageType::Commit, QbftMessageType::RoundChange),
            (QbftMessageType::RoundChange, QbftMessageType::Proposal),
        ] {
            // Arrange: `peer_a` delivered one type.
            let mut duty_state = DutyState::new(RING_SIZE);
            let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
            let recorded_message = consensus_message(recorded, FIRST_ROUND, &[SIGNER]);
            record_consensus(&mut duty_state, &recorded_message, Some(peer_a));
            let other_message = consensus_message(other, FIRST_ROUND, &[SIGNER]);

            // Act
            let from_delivering_peer =
                consensus_limit_verdict(&mut duty_state, &other_message, &peer_a);
            let from_other_peer = consensus_limit_verdict(&mut duty_state, &other_message, &peer_b);

            // Assert: a type that was not accepted yet is not a repeat for either peer.
            assert_eq!(
                from_delivering_peer,
                Ok(()),
                "{other:?} after {recorded:?} from the same peer"
            );
            assert_eq!(
                from_other_peer,
                Ok(()),
                "{other:?} after {recorded:?} from another peer"
            );
        }
    }

    #[test]
    fn test_consensus_repeat_of_own_publish_ignored_for_every_peer() {
        for msg_type in CONSENSUS_TYPES {
            // Arrange: this node published the message, so no peer delivered it.
            let mut duty_state = DutyState::new(RING_SIZE);
            let message = consensus_message(msg_type, FIRST_ROUND, &[SIGNER]);
            record_consensus(&mut duty_state, &message, None);

            for peer in [PeerId::random(), PeerId::random()] {
                // Act
                let verdict = consensus_limit_verdict(&mut duty_state, &message, &peer);

                // Assert: whoever relays it back is not at fault.
                assert_relayed_duplicate(
                    verdict,
                    &format!("own {msg_type:?} relayed back by a peer"),
                );
            }
        }
    }

    #[test]
    fn test_consensus_repeat_verdict_follows_the_peer_that_delivered_each_type() {
        // Arrange: `peer_a` delivered the proposal, `peer_b` the prepare.
        let mut duty_state = DutyState::new(RING_SIZE);
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
        let proposal = consensus_message(QbftMessageType::Proposal, FIRST_ROUND, &[SIGNER]);
        let prepare = consensus_message(QbftMessageType::Prepare, FIRST_ROUND, &[SIGNER]);
        record_consensus(&mut duty_state, &proposal, Some(peer_a));
        record_consensus(&mut duty_state, &prepare, Some(peer_b));

        // Act
        let proposal_from_a = consensus_limit_verdict(&mut duty_state, &proposal, &peer_a);
        let proposal_from_b = consensus_limit_verdict(&mut duty_state, &proposal, &peer_b);
        let prepare_from_a = consensus_limit_verdict(&mut duty_state, &prepare, &peer_a);
        let prepare_from_b = consensus_limit_verdict(&mut duty_state, &prepare, &peer_b);

        // Assert: each peer is at fault only for the type it delivered itself.
        assert_duplicated_message(proposal_from_a, "peer_a repeats its own proposal");
        assert_relayed_duplicate(proposal_from_b, "peer_b relays peer_a's proposal");
        assert_relayed_duplicate(prepare_from_a, "peer_a relays peer_b's prepare");
        assert_duplicated_message(prepare_from_b, "peer_b repeats its own prepare");
    }

    #[test]
    fn test_consensus_peer_counts_accumulate_types_delivered_by_one_peer() {
        // Arrange: `peer_a` delivered every type of the round, one after another.
        let mut duty_state = DutyState::new(RING_SIZE);
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
        let messages =
            CONSENSUS_TYPES.map(|msg_type| consensus_message(msg_type, FIRST_ROUND, &[SIGNER]));
        for message in &messages {
            record_consensus(&mut duty_state, message, Some(peer_a));
        }

        for (message, msg_type) in messages.iter().zip(CONSENSUS_TYPES) {
            // Act
            let from_delivering_peer = consensus_limit_verdict(&mut duty_state, message, &peer_a);
            let from_other_peer = consensus_limit_verdict(&mut duty_state, message, &peer_b);

            // Assert: a later delivery does not erase what the peer delivered before it.
            assert_duplicated_message(
                from_delivering_peer,
                &format!("{msg_type:?} repeated after peer_a delivered every type"),
            );
            assert_relayed_duplicate(
                from_other_peer,
                &format!("{msg_type:?} relayed after peer_a delivered every type"),
            );
        }
    }

    #[test]
    fn test_higher_round_replaces_signer_state_and_clears_peer_counts() {
        // Arrange: `peer_a` delivered the signer's round-1 prepare.
        let mut duty_state = DutyState::new(RING_SIZE);
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
        let next_round = FIRST_ROUND + 1;
        let first_round_prepare =
            consensus_message(QbftMessageType::Prepare, FIRST_ROUND, &[SIGNER]);
        let round_change = consensus_message(QbftMessageType::RoundChange, next_round, &[SIGNER]);
        let next_round_prepare = consensus_message(QbftMessageType::Prepare, next_round, &[SIGNER]);
        record_consensus(&mut duty_state, &first_round_prepare, Some(peer_a));

        // Act: the signer's round-2 round change, also from `peer_a`, replaces the state.
        record_consensus(&mut duty_state, &round_change, Some(peer_a));

        // Assert: the round-1 prepare counts against nobody in round 2.
        assert_eq!(signer_state(&mut duty_state, SIGNER).round, next_round);
        assert_eq!(
            consensus_limit_verdict(&mut duty_state, &next_round_prepare, &peer_a),
            Ok(()),
            "round-2 prepare from the peer that delivered the round-1 prepare"
        );
        assert_eq!(
            consensus_limit_verdict(&mut duty_state, &next_round_prepare, &peer_b),
            Ok(()),
            "round-2 prepare from another peer"
        );
        // Self-check: the new state does track the round-2 message that created it.
        assert_duplicated_message(
            consensus_limit_verdict(&mut duty_state, &round_change, &peer_a),
            "round-2 round change repeated by the peer that delivered it",
        );
    }

    /// Own publishes are recorded without validation and can be recorded out of order, so a
    /// round-1 prepare can follow the same signer's round-2 round change. It must not be
    /// counted as the round-2 prepare.
    #[test]
    fn test_own_lower_round_message_not_counted_in_higher_round_state() {
        // Arrange: this node published the signer's round-2 round change first.
        let mut duty_state = DutyState::new(RING_SIZE);
        let peer = PeerId::random();
        let next_round = FIRST_ROUND + 1;
        let round_change = consensus_message(QbftMessageType::RoundChange, next_round, &[SIGNER]);
        let first_round_prepare =
            consensus_message(QbftMessageType::Prepare, FIRST_ROUND, &[SIGNER]);
        let next_round_prepare = consensus_message(QbftMessageType::Prepare, next_round, &[SIGNER]);
        record_consensus(&mut duty_state, &round_change, None);

        // Act: the round-1 prepare it published earlier is recorded late.
        record_consensus(&mut duty_state, &first_round_prepare, None);

        // Assert: the state stays in round 2 and still admits its first round-2 prepare.
        assert_eq!(signer_state(&mut duty_state, SIGNER).round, next_round);
        assert_eq!(
            consensus_limit_verdict(&mut duty_state, &next_round_prepare, &peer),
            Ok(()),
            "round-2 prepare after an own round-1 prepare recorded late"
        );
        // Self-check: the round-2 state was kept, not replaced by an empty one.
        assert_relayed_duplicate(
            consensus_limit_verdict(&mut duty_state, &round_change, &peer),
            "own round-2 round change relayed back by a peer",
        );
    }

    /// A decided commit records its signer set, not a counter, so it is recorded even when the
    /// signer's state is already in a later round.
    #[test]
    fn test_lower_round_decided_commit_still_records_its_signers() {
        // Arrange: the signer's round-2 round change created its round-2 state.
        let mut duty_state = DutyState::new(RING_SIZE);
        let peer = PeerId::random();
        let next_round = FIRST_ROUND + 1;
        let round_change = consensus_message(QbftMessageType::RoundChange, next_round, &[SIGNER]);
        let decided = consensus_message(QbftMessageType::Commit, FIRST_ROUND, &DECIDED_SIGNERS);
        record_consensus(&mut duty_state, &round_change, Some(peer));

        // Act: a round-1 decided commit that includes the signer arrives afterwards.
        record_consensus(&mut duty_state, &decided, Some(peer));

        // Assert: the round-2 state holds the signer set, so a repeat of it reads as a repeat.
        let state = signer_state(&mut duty_state, SIGNER);
        assert_eq!(state.round, next_round);
        assert!(
            state.has_seen_signers(&DECIDED_SIGNERS),
            "round-1 decided commit not recorded in the round-2 state"
        );
    }

    #[test]
    fn test_multi_signer_commit_never_trips_limit_and_leaves_no_peer_entry() {
        // Arrange
        let mut duty_state = DutyState::new(RING_SIZE);
        let peer_a = PeerId::random();
        let decided = consensus_message(QbftMessageType::Commit, FIRST_ROUND, &DECIDED_SIGNERS);
        let single_signer = consensus_message(QbftMessageType::Commit, FIRST_ROUND, &[SIGNER]);

        // Act: `peer_a` delivers the decided commit.
        record_consensus(&mut duty_state, &decided, Some(peer_a));

        // Assert: no counter moved and nothing was allocated per peer, for any of its signers.
        for signer in DECIDED_SIGNERS {
            let state = signer_state(&mut duty_state, signer);
            assert_eq!(
                state.message_counts,
                MessageCounts::default(),
                "decided commit counted for {signer:?}"
            );
            assert!(
                state.peer_counts.is_none(),
                "decided commit left a per-peer entry for {signer:?}"
            );
        }
        // The decided commit does not use up the signer's single-signer commit either.
        assert_eq!(
            consensus_limit_verdict(&mut duty_state, &single_signer, &peer_a),
            Ok(()),
            "single-signer commit after a decided commit from the same peer"
        );

        // Act: the same peer delivers the signer's single-signer commit, which is counted.
        record_consensus(&mut duty_state, &single_signer, Some(peer_a));

        // Assert: a decided commit is exempt even from the peer whose commit count is used up.
        assert_duplicated_message(
            consensus_limit_verdict(&mut duty_state, &single_signer, &peer_a),
            "single-signer commit repeated by the peer that delivered it",
        );
        assert_eq!(
            consensus_limit_verdict(&mut duty_state, &decided, &peer_a),
            Ok(()),
            "decided commit from a peer whose single-signer commit count is used up"
        );
    }

    #[test]
    fn test_partial_signature_repeat_rejected_for_delivering_peer_and_ignored_for_other_peer() {
        for (kind, other_phase) in [
            (
                PartialSignatureKind::RandaoPartialSig,
                PartialSignatureKind::PostConsensus,
            ),
            (
                PartialSignatureKind::PostConsensus,
                PartialSignatureKind::RandaoPartialSig,
            ),
        ] {
            // Arrange: `peer_a` delivered the accepted packet.
            let mut duty_state = DutyState::new(RING_SIZE);
            let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
            record_partial_signature(&mut duty_state, kind, Some(peer_a));

            // Act
            let from_delivering_peer =
                partial_signature_limit_verdict(&mut duty_state, kind, &peer_a);
            let from_other_peer = partial_signature_limit_verdict(&mut duty_state, kind, &peer_b);
            let other_phase_from_delivering_peer =
                partial_signature_limit_verdict(&mut duty_state, other_phase, &peer_a);

            // Assert: only the peer that delivered the first copy is at fault for the repeat,
            // and the other phase has its own count.
            assert_invalid_partial_signature_type_count(
                from_delivering_peer,
                &format!("{kind:?} repeated by the peer that delivered it"),
            );
            assert_relayed_duplicate(
                from_other_peer,
                &format!("{kind:?} relayed by another peer"),
            );
            assert_eq!(
                other_phase_from_delivering_peer,
                Ok(()),
                "{other_phase:?} after {kind:?} from the same peer"
            );
        }
    }

    #[test]
    fn test_partial_signature_repeat_of_own_publish_ignored_for_every_peer() {
        for kind in COUNTED_PARTIAL_KINDS {
            // Arrange: this node published the packet, so no peer delivered it.
            let mut duty_state = DutyState::new(RING_SIZE);
            record_partial_signature(&mut duty_state, kind, None);

            for peer in [PeerId::random(), PeerId::random()] {
                // Act
                let verdict = partial_signature_limit_verdict(&mut duty_state, kind, &peer);

                // Assert: whoever relays it back is not at fault.
                assert_relayed_duplicate(verdict, &format!("own {kind:?} relayed back by a peer"));
            }
        }
    }

    /// Own publishes are recorded without a limit check, so a counter can be asked to go past
    /// `u8::MAX`. It must stay there: an overflow panics in debug builds and wraps to a count
    /// that no longer reads as a repeat in release builds.
    #[test]
    fn test_own_publish_counts_saturate_and_still_read_as_repeats() {
        // Arrange
        let mut duty_state = DutyState::new(RING_SIZE);
        let peer = PeerId::random();
        let consensus_messages =
            CONSENSUS_TYPES.map(|msg_type| consensus_message(msg_type, FIRST_ROUND, &[SIGNER]));

        // Act: publish every counted type more often than its counter can hold.
        for _ in 0..OWN_PUBLISH_COUNT {
            for message in &consensus_messages {
                record_consensus(&mut duty_state, message, None);
            }
            for kind in COUNTED_PARTIAL_KINDS {
                record_partial_signature(&mut duty_state, kind, None);
            }
        }

        // Assert: every counter stopped at its maximum and every type is still a repeat.
        assert_eq!(
            signer_state(&mut duty_state, SIGNER).message_counts,
            MessageCounts {
                pre_consensus: u8::MAX,
                proposal: u8::MAX,
                prepare: u8::MAX,
                commit: u8::MAX,
                round_change: u8::MAX,
                post_consensus: u8::MAX,
            }
        );
        for (message, msg_type) in consensus_messages.iter().zip(CONSENSUS_TYPES) {
            assert_relayed_duplicate(
                consensus_limit_verdict(&mut duty_state, message, &peer),
                &format!("own {msg_type:?} relayed back after {OWN_PUBLISH_COUNT} publishes"),
            );
        }
        for kind in COUNTED_PARTIAL_KINDS {
            assert_relayed_duplicate(
                partial_signature_limit_verdict(&mut duty_state, kind, &peer),
                &format!("own {kind:?} relayed back after {OWN_PUBLISH_COUNT} publishes"),
            );
        }
    }
}
