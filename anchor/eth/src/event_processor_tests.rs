use alloy::primitives::Address;
use database::test_utils::{generators, queries};
use ssv_types::OperatorId;
use tokio::sync::mpsc::error::TryRecvError;

use crate::test_fixtures::{
    ProcessorFixture, create_valid_shares_data_for_owner_and_nonce,
    create_validator_added_log_at_position,
};

#[test]
fn occupied_share_lookup_skips_registration_and_commits_nonce() {
    let mut fixture = ProcessorFixture::new();
    let mut operator_ids = fixture.get_operator_ids();
    operator_ids.sort_unstable();
    let peer_operator = OperatorId(*operator_ids.last().unwrap());
    assert_ne!(fixture.db.state().get_own_id(), Some(peer_operator));

    let owner = Address::random();
    let ordinary_registration = |nonce, block| {
        let (shares, pubkey) =
            create_valid_shares_data_for_owner_and_nonce(&operator_ids, owner, nonce);
        let log = create_validator_added_log_at_position(
            owner,
            operator_ids.clone(),
            pubkey.serialize().to_vec().into(),
            shares,
            block,
            0,
            0,
        );
        (log, pubkey)
    };
    let skipped_block = 12346;
    let accepted_block = skipped_block + 1;
    let (skipped_log, skipped_pubkey) = ordinary_registration(0, skipped_block);
    let (accepted_log, accepted_pubkey) = ordinary_registration(1, accepted_block);

    // Both events use ordinary shares. Only the lookup outcome is synthetic.
    fixture.processor.occupied_share_key = Some((peer_operator, generators::pubkey::random()));
    fixture
        .processor
        .process_logs(vec![skipped_log], true, skipped_block)
        .expect("an occupied share key should not abort the block");

    assert_eq!(fixture.db.get_nonce_for_owner(owner).unwrap(), Some(0));
    {
        let mut conn = fixture.db.connection().unwrap();
        let tx = conn.transaction().unwrap();
        assert_eq!(
            queries::get_metadata(&tx).unwrap().block_number,
            skipped_block
        );
        assert!(
            fixture
                .db
                .get_validator_metadata_tx(&skipped_pubkey, &tx)
                .unwrap()
                .is_none()
        );
    }
    assert!(matches!(
        fixture.index_sync_rx.try_recv(),
        Err(TryRecvError::Empty)
    ));

    fixture.processor.occupied_share_key = None;
    fixture
        .processor
        .process_logs(vec![accepted_log], true, accepted_block)
        .expect("the next ordinary registration should not abort the block");

    assert_eq!(fixture.db.get_nonce_for_owner(owner).unwrap(), Some(1));
    let mut conn = fixture.db.connection().unwrap();
    let tx = conn.transaction().unwrap();
    assert_eq!(
        queries::get_metadata(&tx).unwrap().block_number,
        accepted_block
    );
    assert!(
        fixture
            .db
            .get_validator_metadata_tx(&accepted_pubkey, &tx)
            .unwrap()
            .is_some()
    );
    assert_eq!(fixture.index_sync_rx.try_recv().unwrap(), accepted_pubkey);
}
