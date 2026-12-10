use std::sync::Arc;

use database::{NetworkState, NonUniqueIndex, UniqueIndex};
use libp2p::{
    PeerId,
    gossipsub::{Message, MessageAcceptance, MessageId},
};
use message_validator::{
    DutiesProvider, TopicContext, ValidatedMessage, ValidatedSSVMessage, ValidationFailure,
    ValidationResult, Validator,
};
use operator_doppelganger::OperatorDoppelgangerService;
use qbft_manager::QbftManager;
use signature_collector::SignatureCollectorManager;
use slot_clock::SlotClock;
use ssv_types::msgid::{DutyExecutor, Role};
use tokio::sync::{mpsc, mpsc::error::TrySendError, watch};
use tracing::{debug, debug_span, error, trace};

use crate::MessageReceiver;

const RECEIVER_NAME: &str = "message_receiver";

pub struct Outcome {
    pub message_id: MessageId,
    pub propagation_source: PeerId,
    pub action: MessageAcceptance,
}

/// A message receiver that passes messages to responsible managers.
pub struct NetworkMessageReceiver<E: types::EthSpec, S: SlotClock, D: DutiesProvider> {
    slot_clock: S,
    glamsterdam_epoch: Option<u64>,
    processor: processor::Senders,
    qbft_manager: Arc<QbftManager<E, S>>,
    signature_collector: Arc<SignatureCollectorManager<S>>,
    network_state_rx: watch::Receiver<NetworkState>,
    is_synced: watch::Receiver<bool>,
    outcome_tx: mpsc::Sender<Outcome>,
    validator: Arc<Validator<S, D>>,
    doppelganger_service: Option<Arc<OperatorDoppelgangerService>>,
}

impl<E: types::EthSpec, S: SlotClock + 'static, D: DutiesProvider> NetworkMessageReceiver<E, S, D> {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        slot_clock: S,
        glamsterdam_epoch: Option<u64>,
        processor: processor::Senders,
        qbft_manager: Arc<QbftManager<E, S>>,
        signature_collector: Arc<SignatureCollectorManager<S>>,
        network_state_rx: watch::Receiver<NetworkState>,
        is_synced: watch::Receiver<bool>,
        outcome_tx: mpsc::Sender<Outcome>,
        validator: Arc<Validator<S, D>>,
        doppelganger_service: Option<Arc<OperatorDoppelgangerService>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            slot_clock,
            glamsterdam_epoch,
            processor,
            qbft_manager,
            signature_collector,
            network_state_rx,
            is_synced,
            outcome_tx,
            validator,
            doppelganger_service,
        })
    }
}

impl<E: types::EthSpec, S: SlotClock + 'static, D: DutiesProvider> MessageReceiver
    for Arc<NetworkMessageReceiver<E, S, D>>
{
    fn receive(
        &self,
        propagation_source: PeerId,
        message_id: MessageId,
        message: Message,
        topic_context: TopicContext,
    ) -> Result<(), crate::Error> {
        // Messages can enter validation under both IDs during the switch. Queue delay must
        // not change which epoch the receiving peer observed.
        let in_fork_epoch = self.glamsterdam_epoch.is_some_and(|epoch| {
            self.slot_clock.now().is_some_and(|slot| {
                (slot - self.slot_clock.genesis_slot())
                    .epoch(E::slots_per_epoch())
                    .as_u64()
                    == epoch
            })
        });
        let receiver = self.clone();
        self.processor.urgent_consensus.send_blocking(
            move || {
                let span = debug_span!("message_receiver", msg=%message_id);
                let _enter = span.enter();

                let result = receiver.validator.validate(
                    &message.data,
                    &topic_context,
                    propagation_source,
                );

                let mut action = match result.as_result() {
                    Err(ValidationFailure::DuplicatedMessage { .. }
                        | ValidationFailure::InvalidPartialSignatureTypeCount { .. }) if in_fork_epoch => MessageAcceptance::Ignore,
                    _ => MessageAcceptance::from(&result),
                };

                // If we are not synced, do not punish peers to avoid banning peers during
                // historical sync.
                if let MessageAcceptance::Reject = action && !*receiver.is_synced.borrow() {
                    action = MessageAcceptance::Ignore;
                }

                if let Err(err) = receiver.outcome_tx.try_send(Outcome {
                    message_id: message_id.clone(),
                    propagation_source,
                    action,
                }) {
                    match err {
                        TrySendError::Closed(_) => {
                            error!("Validation result receiver dropped");
                        }
                        TrySendError::Full(_) => {
                            error!("Validation result receiver full");
                        }
                    }
                }

                let ValidatedMessage {
                    signed_ssv_message,
                    ssv_message,
                } = match result {
                    ValidationResult::Success(message) => message,
                    ValidationResult::PreDecodeFailure(failure) => {
                        debug!(
                            peer_id = %propagation_source,
                            msg = hex::encode(&message.data),
                            ?failure,
                            "Validation failure"
                        );
                        return
                    }
                    ValidationResult::PostDecodeFailure(failure, msg) => {
                        debug!(peer_id = %propagation_source, %msg, ?failure, "Validation failure");
                        return
                    }
                };

                let msg_id = signed_ssv_message.ssv_message().msg_id().clone();

                match msg_id.duty_executor() {
                    Some(DutyExecutor::Validator(validator)) => {
                        if receiver
                            .network_state_rx
                            .borrow()
                            .shares()
                            .get_by(&validator)
                            .is_none()
                        {
                            // We are not a signer for this validator, return without passing.
                            trace!(gosspisub_message_id = ?message_id, ssv_msg_id = ?msg_id, ?validator, "Not interested");
                            return;
                        }
                    }
                    Some(DutyExecutor::Committee(committee_id)) => {
                        let state = receiver.network_state_rx.borrow();
                        let Some(own_id) = state.get_own_id() else {
                            // We do not know who we are yet.
                            return;
                        };

                        // We only need to check one cluster, as all clusters will have the same set
                        // of operators.
                        let is_member = state
                            .clusters()
                            .get_all_by(&committee_id)
                            .next()
                            .map(|c| c.cluster_members.contains(&own_id))
                            .unwrap_or(false);

                        if !is_member {
                            // We are not a member for this committee, return without passing.
                            trace!(gossipsub_message_id = ?message_id, ssv_msg_id = ?msg_id, ?committee_id, "Not interested");
                            return;
                        }
                    }
                    None => {
                        error!(gossipsub_message_id = ?message_id, ssv_msg_id = ?msg_id, "Invalid message ID");
                        return;
                    }
                }

                // Check for operator doppelgänger before processing any message
                if let Some(service) = &receiver.doppelganger_service {
                    // If in monitoring mode, check for twin and drop message
                    if service.is_monitoring() {
                        service.check_message(&signed_ssv_message, &ssv_message);
                        // Drop message during monitoring period - don't process
                        return;
                    }
                }

                match ssv_message {
                    ValidatedSSVMessage::QbftMessage(qbft_message) => {
                        if let Err(err) = receiver
                            .qbft_manager
                            .receive_data(signed_ssv_message, qbft_message)
                        {
                            error!(gossipsub_message_id = ?message_id, ssv_msg_id = ?msg_id, ?err, "Unable to receive QBFT message");
                        }
                    }
                    ValidatedSSVMessage::PartialSignatureMessages(messages) => {
                        let result = if msg_id.role() == Some(Role::Proposer) {
                            receiver.signature_collector.receive_proposer_partial_signatures(messages)
                        } else {
                            receiver.signature_collector.receive_partial_signatures(messages)
                        };
                        if let Err(err) = result {
                            error!(gossipsub_message_id = ?message_id, ssv_msg_id = ?msg_id, ?err, "Unable to receive partial signature message");
                        }
                    }

                }
            },
            RECEIVER_NAME,
        )?;
        Ok(())
    }
}
