#[cfg(test)]
mod share_pubkey_tests {
    use std::collections::HashMap;

    use bls::PublicKeyBytes;
    use ssv_types::{OperatorId, ValidatorIndex};

    use crate::{
        NetworkDatabase, PendingStateUpdates,
        test_utils::{
            FileTestFixture, InMemoryTestFixture, TEST_NETWORK, commit_and_publish, generators,
        },
    };

    /// Index well outside the fixture's random range (0..100)
    const NON_EXISTENT_VALIDATOR_INDEX: ValidatorIndex = ValidatorIndex(999_999);

    fn assert_share_pubkeys(
        result: &HashMap<OperatorId, PublicKeyBytes>,
        fixture: &InMemoryTestFixture,
    ) {
        assert_eq!(result.len(), fixture.shares.len());
        for share in &fixture.shares {
            let pubkey = result
                .get(&share.operator_id)
                .expect("operator should be present in result");
            assert_eq!(*pubkey, share.share_pubkey);
        }
    }

    #[test]
    fn test_get_share_pubkeys() {
        // Arrange
        let fixture = InMemoryTestFixture::new();
        let validator_index = fixture
            .validator
            .index
            .expect("fixture validator should have an index");

        // Act
        let by_pubkey = fixture
            .db
            .get_share_pubkeys_for_validator(&fixture.validator.public_key)
            .expect("query by pubkey should succeed");
        let by_index = fixture
            .db
            .get_share_pubkeys_for_validator_index(validator_index)
            .expect("query by index should succeed");

        // Assert
        assert_share_pubkeys(&by_pubkey, &fixture);
        assert_share_pubkeys(&by_index, &fixture);
    }

    #[test]
    fn test_get_share_pubkeys_empty() {
        // Arrange
        let fixture = InMemoryTestFixture::new_empty();

        // Act
        let by_pubkey = fixture
            .db
            .get_share_pubkeys_for_validator(&generators::pubkey::random())
            .expect("query by pubkey should succeed on empty db");
        let by_index = fixture
            .db
            .get_share_pubkeys_for_validator_index(NON_EXISTENT_VALIDATOR_INDEX)
            .expect("query by index should succeed on empty db");

        // Assert
        assert!(by_pubkey.is_empty());
        assert!(by_index.is_empty());
    }

    #[test]
    fn test_validator_using_share_key_matches_exact_operator_pair() {
        let fixture = InMemoryTestFixture::new();
        let mut conn = fixture.db.connection().unwrap();
        let tx = conn.transaction().unwrap();
        let local_share = &fixture.shares[0];
        let peer_share = &fixture.shares[1];

        for (operator_id, share_pubkey, expected) in [
            (
                peer_share.operator_id,
                &peer_share.share_pubkey,
                Some(fixture.validator.public_key),
            ),
            (local_share.operator_id, &peer_share.share_pubkey, None),
            (peer_share.operator_id, &local_share.share_pubkey, None),
        ] {
            assert_eq!(
                fixture
                    .db
                    .validator_using_share_key_tx(operator_id, share_pubkey, &tx)
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn test_validator_using_share_key_observes_uncommitted_insert_and_rollback() {
        let fixture = InMemoryTestFixture::new();
        let (validator, shares) = generators::validator::with_consistent_shares(&fixture.cluster);
        let (operator_id, share_pubkey) = (shares[1].operator_id, shares[1].share_pubkey);
        let mut conn = fixture.db.connection().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingStateUpdates::default();
        fixture
            .db
            .insert_validator_tx(
                fixture.cluster.clone(),
                &validator,
                shares,
                &tx,
                &mut pending,
            )
            .unwrap();

        assert_eq!(
            fixture
                .db
                .validator_using_share_key_tx(operator_id, &share_pubkey, &tx)
                .unwrap(),
            Some(validator.public_key)
        );

        tx.rollback().unwrap();
        let tx = conn.transaction().unwrap();
        assert_eq!(
            fixture
                .db
                .validator_using_share_key_tx(operator_id, &share_pubkey, &tx)
                .unwrap(),
            None
        );
    }

    #[test]
    fn test_liquidated_share_pair_survives_reopen_until_validator_removal() {
        let mut fixture = FileTestFixture::new();
        let (operator_id, share_pubkey) = (
            fixture.shares[1].operator_id,
            fixture.shares[1].share_pubkey,
        );
        let validator_pubkey = fixture.validator.public_key;
        let mut conn = fixture.db.connection().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingStateUpdates::default();
        fixture
            .db
            .update_status_tx(fixture.cluster.cluster_id, true, &tx, &mut pending)
            .unwrap();
        commit_and_publish(&fixture.db, tx, pending);

        let path = fixture.path.clone();
        let pubkey = fixture.pubkey.clone();
        drop(conn);
        drop(fixture.data.db);
        fixture.data.db = NetworkDatabase::new(&path, &pubkey, TEST_NETWORK).unwrap();

        let mut conn = fixture.db.connection().unwrap();
        let tx = conn.transaction().unwrap();
        assert!(
            fixture
                .db
                .get_cluster_by_validator_tx(&validator_pubkey, &tx)
                .unwrap()
                .unwrap()
                .liquidated
        );
        assert_eq!(
            fixture
                .db
                .validator_using_share_key_tx(operator_id, &share_pubkey, &tx)
                .unwrap(),
            Some(validator_pubkey)
        );

        let mut pending = PendingStateUpdates::default();
        fixture
            .db
            .delete_validator_tx(&validator_pubkey, &tx, &mut pending)
            .unwrap();
        assert_eq!(
            fixture
                .db
                .validator_using_share_key_tx(operator_id, &share_pubkey, &tx)
                .unwrap(),
            None
        );
        commit_and_publish(&fixture.db, tx, pending);
    }
}
