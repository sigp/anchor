use ssv_types::msgid::{DutyExecutor, Role};

use super::*;

#[derive(Default)]
struct Outbox(Vec<(QbftMessageType, u64)>);

impl MessageSender for Outbox {
    fn send(&mut self, msg: UnsignedWrappedQbftMessage) {
        self.0
            .push((msg.qbft_message.qbft_message_type, msg.qbft_message.round));
    }
}

type Instance = Qbft<DefaultLeaderFunction, TestData, Outbox>;

const CUTOFF_ROLES: [Role; 3] = [Role::Committee, Role::Aggregator, Role::AggregatorCommittee];

fn instance(role: Role, round: u64) -> Instance {
    let executor = if role.is_committee_role() {
        DutyExecutor::Committee(Default::default())
    } else {
        DutyExecutor::Validator(Decode::from_ssz_bytes(&[0; 48]).unwrap())
    };
    // At height zero operator 4 leads round 12, so the full-quorum case would propose.
    let config = ConfigBuilder::new(OperatorId(4), 0.into(), (1..=4).map(OperatorId).collect())
        .with_max_rounds(role.max_round().unwrap() as usize)
        .with_round(round.into())
        .build()
        .unwrap();
    let mut instance = Qbft::new(
        config,
        TestData(42),
        Box::new(NoDataValidation),
        MessageId::new(&Default::default(), role, &executor),
        Outbox::default(),
    );
    instance.message_sender.0.clear();
    instance
}

fn round_change(peer: &Instance, signer: u64) -> WrappedQbftMessage {
    let message = peer
        .new_unsigned_message(
            QbftMessageType::RoundChange,
            Hash256::default(),
            vec![],
            vec![],
        )
        .unwrap();
    convert_unsigned_to_signed(message, OperatorId(signer))
}

fn assert_cutoff(instance: &Instance) {
    assert_eq!(instance.get_round(), 12.into());
    assert!(matches!(instance.completed(), Some(Completed::TimedOut)));
    assert!(
        instance.message_sender.0.is_empty(),
        "unexpected output {:?}",
        instance.message_sender.0
    );
}

#[test]
fn timeout_stops_after_the_roles_last_working_round() {
    for (role, last_round) in [
        (Role::Committee, 11),
        (Role::Aggregator, 11),
        (Role::Proposer, 2),
        (Role::SyncCommittee, 6),
        (Role::AggregatorCommittee, 11),
    ] {
        let mut local = instance(role, last_round - 1);
        local.end_round();
        assert_eq!(local.get_round(), last_round.into());
        assert!(local.completed().is_none());
        assert_eq!(
            local.message_sender.0,
            [(QbftMessageType::RoundChange, last_round)]
        );

        local.message_sender.0.clear();
        local.end_round();
        assert!(
            matches!(local.completed(), Some(Completed::TimedOut)),
            "{role:?}"
        );
        assert!(local.message_sender.0.is_empty(), "{role:?}");
        if CUTOFF_ROLES.contains(&role) {
            assert_eq!(local.get_round(), 12.into());
        }
    }
}

#[test]
fn partial_quorum_at_cutoff_stops_before_sending_round_change() {
    for role in CUTOFF_ROLES {
        let mut local = instance(role, 11);
        let peer = instance(role, 12);

        local.receive(round_change(&peer, 1)).unwrap();
        assert!(local.completed().is_none());
        assert_eq!(local.get_round(), 11.into());
        assert!(local.message_sender.0.is_empty());

        local.receive(round_change(&peer, 2)).unwrap();
        assert_cutoff(&local);
    }
}

#[test]
fn mixed_quorum_advances_to_11_then_full_quorum_stops_before_proposing() {
    for role in CUTOFF_ROLES {
        let mut local = instance(role, 10);
        let lower = instance(role, 11);
        let higher = instance(role, 12);

        // The same signer appears in both rounds. The second distinct signer selects 11.
        local.receive(round_change(&lower, 1)).unwrap();
        local.receive(round_change(&higher, 1)).unwrap();
        local.receive(round_change(&higher, 2)).unwrap();
        assert_eq!(local.get_round(), 11.into());
        assert!(local.completed().is_none());
        assert_eq!(local.message_sender.0, [(QbftMessageType::RoundChange, 11)]);

        local.message_sender.0.clear();
        local.receive(round_change(&higher, 3)).unwrap();
        assert_cutoff(&local);
    }
}

#[test]
fn future_proposal_requires_justification_before_cutoff_and_emits_no_prepare() {
    for role in CUTOFF_ROLES {
        let mut local = instance(role, 11);
        let peer = instance(role, 12);
        let proposal = |signers: &[u64]| {
            let justifications = signers
                .iter()
                .map(|&id| round_change(&peer, id).signed_message)
                .collect();
            let message = peer
                .new_unsigned_message(
                    QbftMessageType::Proposal,
                    peer.start_data_hash,
                    justifications,
                    vec![],
                )
                .unwrap();
            convert_unsigned_to_signed(message, OperatorId(4))
        };

        assert_eq!(
            local.receive(proposal(&[1, 2])),
            Err(QbftError::ProposalRoundChangeJustificationNoQuorum)
        );
        assert_eq!(local.get_round(), 11.into());
        assert!(local.completed().is_none());
        assert!(local.message_sender.0.is_empty());

        local.receive(proposal(&[1, 2, 3])).unwrap();
        assert_cutoff(&local);
    }
}
