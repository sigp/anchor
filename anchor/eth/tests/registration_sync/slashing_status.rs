use database::test_utils::FileTestFixture;
use eth::event_processor::{EventProcessor, Mode};
use slashing_protection::{InvalidBlock, NotSafe, Safe, SlashingDatabase};
use types::{Hash256, Slot};

use super::*;

/// A restored slashing database can contain an earlier proposal and a disabled signing key
/// even though the registration has yet to be reconstructed in the registry.
fn process_registration_with_disabled_key(live: bool) {
    let registration = REGISTRATIONS
        .lines()
        .map(Registration::parse)
        .find(|registration| registration.label == "pop_at_the_fork")
        .unwrap();
    let key = registration.key;
    let fixture = FileTestFixture::new();
    let path = fixture.path.with_file_name("slashing_protection.sqlite");
    let slashing = SlashingDatabase::create(&path).unwrap();
    slashing.register_validator(key).unwrap();
    let slot = Slot::new(42);
    let signed = Hash256::repeat_byte(1);
    assert_eq!(
        slashing.check_and_insert_block_signing_root(&key, slot, signed.into()),
        Ok(Safe::Valid)
    );
    slashing
        .with_transaction(|txn| {
            let id = slashing.get_validator_id_in_txn(txn, &key)?;
            slashing.update_validator_status(txn, id, false)
        })
        .unwrap();
    assert_eq!(
        slashing.get_validator_id(&key),
        Err(NotSafe::DisabledValidator(key))
    );
    drop(slashing);

    let (index_sync_tx, mut indices) = unbounded_channel();
    let (exit_tx, _exits) = unbounded_channel();
    let processor = EventProcessor::new(
        Arc::new(fixture.data.db),
        Mode::Node {
            index_sync_tx,
            exit_tx,
            slashing_protection: Arc::new(SlashingDatabase::open(&path).unwrap()),
        },
    )
    .with_registration_fork(FORK_EPOCH, CHAIN_ID, CONTRACT.parse().unwrap());
    processor
        .process_logs_from_fork_block(
            vec![registration.log(false)],
            live,
            registration.number,
            Some(registration.number),
        )
        .unwrap();
    assert_eq!(indices.try_recv().unwrap(), key);
    assert_eq!(
        processor.db.state().get_last_processed_block(),
        registration.number
    );
    drop(processor);

    let slashing = SlashingDatabase::open(&path).unwrap();
    let history = slashing
        .export_interchange_info(Hash256::ZERO, Some(&[key]))
        .unwrap();
    let [proposal] = history.data[0].signed_blocks.as_slice() else {
        panic!("expected the proposal recorded before disabling the key")
    };
    assert_eq!(proposal.slot, slot);
    assert_eq!(proposal.signing_root, Some(signed));
    let next_proposal = slashing.check_and_insert_block_signing_root(
        &key,
        slot + 1,
        Hash256::repeat_byte(2).into(),
    );
    if live {
        assert_eq!(next_proposal, Ok(Safe::Valid));
        assert!(matches!(
            slashing.check_and_insert_block_signing_root(
                &key,
                slot,
                Hash256::repeat_byte(2).into()
            ),
            Err(NotSafe::InvalidBlock(InvalidBlock::DoubleBlockProposal(_)))
        ));
    } else {
        assert_eq!(next_proposal, Err(NotSafe::DisabledValidator(key)));
    }
}

#[test]
fn historical_registration_keeps_a_previously_disabled_key_disabled() {
    process_registration_with_disabled_key(false);
}

#[test]
fn live_registration_reenables_a_previously_disabled_key() {
    process_registration_with_disabled_key(true);
}
