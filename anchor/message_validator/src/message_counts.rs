use ssv_types::{
    consensus::QbftMessageType, message::SignedSSVMessage, partial_sig::PartialSignatureKind,
};

const MAX_MESSAGES_PER_ROUND: u8 = 1;

/// MessageCounts tracks different types of message counts per slot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MessageCounts {
    pub(crate) pre_consensus: u8,
    pub(crate) proposal: u8,
    pub(crate) prepare: u8,
    pub(crate) commit: u8,
    pub(crate) round_change: u8,
    pub(crate) post_consensus: u8,
}

impl MessageCounts {
    /// Names the consensus message type whose per-round limit these counts already reached,
    /// if `msg_type` is that type.
    pub fn consensus_limit_reached(
        &self,
        signed_message: &SignedSSVMessage,
        msg_type: QbftMessageType,
    ) -> Option<&'static str> {
        match msg_type {
            QbftMessageType::Proposal if self.proposal >= MAX_MESSAGES_PER_ROUND => {
                Some("proposal")
            }
            QbftMessageType::Prepare if self.prepare >= MAX_MESSAGES_PER_ROUND => Some("prepare"),
            QbftMessageType::Commit
                if signed_message.operator_ids().len() == 1
                    && self.commit >= MAX_MESSAGES_PER_ROUND =>
            {
                Some("commit")
            }
            QbftMessageType::RoundChange if self.round_change >= MAX_MESSAGES_PER_ROUND => {
                Some("round change")
            }
            _ => None,
        }
    }

    /// Names the partial signature phase whose limit these counts already reached, if `kind`
    /// belongs to that phase.
    pub fn partial_signature_limit_reached(
        &self,
        kind: PartialSignatureKind,
    ) -> Option<&'static str> {
        match kind {
            PartialSignatureKind::RandaoPartialSig
            | PartialSignatureKind::SelectionProofPartialSig
            | PartialSignatureKind::ContributionProofs
            | PartialSignatureKind::ValidatorRegistration
            | PartialSignatureKind::VoluntaryExit
            | PartialSignatureKind::AggregatorCommitteePartialSig
            | PartialSignatureKind::PTCAttester => {
                (self.pre_consensus >= MAX_MESSAGES_PER_ROUND).then_some("pre-consensus")
            }
            PartialSignatureKind::PostConsensus => {
                (self.post_consensus >= MAX_MESSAGES_PER_ROUND).then_some("post-consensus")
            }
            // ProposerPreferences and RequestAuth do not use the shared pre_consensus round
            // cap: each has its own distinct-signing-root budget on `SignerState` instead
            PartialSignatureKind::ProposerPreferences | PartialSignatureKind::RequestAuth => None,
        }
    }

    pub fn record_consensus_message(&mut self, msg_type: QbftMessageType, signer_count: usize) {
        // Increment the appropriate message counter
        match msg_type {
            QbftMessageType::Proposal => self.proposal = self.proposal.saturating_add(1),
            QbftMessageType::Prepare => self.prepare = self.prepare.saturating_add(1),
            QbftMessageType::Commit => {
                // Commit messages with more than one signer (also known as Decided messages) are
                // not counted
                if signer_count == 1 {
                    self.commit = self.commit.saturating_add(1);
                }
            }
            QbftMessageType::RoundChange => self.round_change = self.round_change.saturating_add(1),
        }
    }

    /// Records a partial signature message by incrementing the appropriate counter
    pub fn record_partial_signature(&mut self, kind: PartialSignatureKind) {
        match kind {
            PartialSignatureKind::RandaoPartialSig
            | PartialSignatureKind::SelectionProofPartialSig
            | PartialSignatureKind::ContributionProofs
            | PartialSignatureKind::ValidatorRegistration
            | PartialSignatureKind::VoluntaryExit
            | PartialSignatureKind::AggregatorCommitteePartialSig
            | PartialSignatureKind::PTCAttester => {
                self.pre_consensus = self.pre_consensus.saturating_add(1)
            }
            PartialSignatureKind::PostConsensus => {
                self.post_consensus = self.post_consensus.saturating_add(1)
            }
            // ProposerPreferences and RequestAuth are tracked per signing-root on
            // `SignerState`, not via a shared counter.
            PartialSignatureKind::ProposerPreferences | PartialSignatureKind::RequestAuth => {}
        }
    }
}
