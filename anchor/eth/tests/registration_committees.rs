mod common;

use alloy::{
    primitives::{Address, B256, keccak256},
    rpc::types::Log,
};
use bls::{PublicKeyBytes, impls::blst::DST};
use blst::min_pk::SecretKey;
use common::{
    ProcessorFixture, create_operator_added_log_at_position, create_valid_rsa_public_key_bytes,
    create_valid_shares_data_for_owner_and_nonce, create_validator_added_log_at_position,
};
use ssv_types::{ENCRYPTED_KEY_LENGTH, quorum_size};

const OWNER: Address = Address::repeat_byte(0x12);
const CONTRACT: Address = Address::repeat_byte(0x34);
const CHAIN_ID: u64 = 560048;
// Operators are added in block 1 and the first registration is in block 2.
const BLOCK: u64 = 2;

fn fixture_key(value: u64) -> SecretKey {
    let mut bytes = [0; 32];
    bytes[24..].copy_from_slice(&value.to_be_bytes());
    SecretKey::from_bytes(&bytes).unwrap()
}

/// A registry with the fork configured and operators `1..=count`.
fn registry(count: u64) -> ProcessorFixture {
    let mut fixture = ProcessorFixture::new_empty();
    fixture.processor = fixture
        .processor
        .with_registration_fork(1, CHAIN_ID, CONTRACT);
    let operators = (1..=count)
        .map(|id| {
            create_operator_added_log_at_position(
                id,
                OWNER,
                create_valid_rsa_public_key_bytes(),
                0,
                1,
                0,
                id,
            )
        })
        .collect();
    fixture.processor.process_logs(operators, true, 1).unwrap();
    fixture
}

/// A valid proof-layout registration of operators `1..=count` at the owner's `nonce`.
fn proof_registration(count: u64, nonce: u16, block: u64) -> (PublicKeyBytes, Log) {
    let validator = fixture_key(count);
    let validator_key = validator.sk_to_pk().compress();
    let operator_ids: Vec<_> = (1..=count).collect();
    let mut data = validator
        .sign(keccak256(format!("{OWNER}:{nonce}")).as_slice(), DST, &[])
        .compress()
        .to_vec();
    let mut ciphertexts = Vec::new();
    let mut proofs = Vec::new();
    let degree = quorum_size(count as usize) as u32 - 1;
    for id in &operator_ids {
        // f(0) is the validator key and the polynomial has exactly the quorum degree.
        let key = fixture_key(count + id.pow(degree));
        let pk = key.sk_to_pk().compress();
        let encrypted = [*id as u8; ENCRYPTED_KEY_LENGTH];
        let message = keccak256(
            [
                b"SSV_SHARE_POP_V1".as_slice(),
                &CHAIN_ID.to_be_bytes(),
                CONTRACT.as_slice(),
                OWNER.as_slice(),
                &nonce.to_be_bytes(),
                &validator_key,
                &pk,
                &id.to_be_bytes(),
                keccak256(encrypted).as_slice(),
            ]
            .concat(),
        );
        data.extend_from_slice(&pk);
        ciphertexts.extend_from_slice(&encrypted);
        proofs.extend_from_slice(&key.sign(message.as_slice(), DST, &[]).compress());
    }
    data.extend(ciphertexts);
    data.extend(proofs);
    let mut log = create_validator_added_log_at_position(
        OWNER,
        operator_ids,
        validator_key.to_vec().into(),
        data.into(),
        block,
        0,
        0,
    );
    log.block_hash = Some(B256::with_last_byte(block as u8));
    (PublicKeyBytes::deserialize(&validator_key).unwrap(), log)
}

/// A valid legacy-layout registration of operators 1 to 4 at the owner's `nonce`.
fn legacy_registration(nonce: u16, block: u64) -> (PublicKeyBytes, Log) {
    let (shares, pubkey) =
        create_valid_shares_data_for_owner_and_nonce(&[1, 2, 3, 4], OWNER, nonce);
    let mut log = create_validator_added_log_at_position(
        OWNER,
        vec![1, 2, 3, 4],
        pubkey.serialize().to_vec().into(),
        shares,
        block,
        0,
        0,
    );
    log.block_hash = Some(B256::with_last_byte(block as u8));
    (pubkey, log)
}

/// Process one registration in `BLOCK` of a fresh registry and check what was stored.
fn check_registration(
    (pubkey, log): (PublicKeyBytes, Log),
    first_proof_block: Option<u64>,
    accepted: bool,
) {
    let mut fixture = registry(4);
    let case = format!(
        "hash={:?} first_proof_block={first_proof_block:?}",
        log.block_hash
    );

    // A rejected registration is skipped. Its block still commits and uses up the nonce.
    fixture
        .processor
        .process_logs_from_fork_block(vec![log], true, BLOCK, first_proof_block)
        .unwrap();

    assert_eq!(
        fixture.db.state().get_last_processed_block(),
        BLOCK,
        "{case}"
    );
    assert_eq!(
        fixture.db.get_nonce_for_owner(OWNER).unwrap(),
        Some(0),
        "{case}"
    );
    let stored = fixture.db.get_share_pubkeys_for_validator(&pubkey).unwrap();
    assert_eq!(stored.len(), if accepted { 4 } else { 0 }, "{case}");
    assert_eq!(
        fixture.index_sync_rx.try_recv().ok(),
        accepted.then_some(pubkey),
        "{case}"
    );
    assert!(fixture.index_sync_rx.try_recv().is_err(), "{case}");
}

#[test]
fn registers_proof_shares_for_each_supported_committee_size() {
    let mut fixture = registry(13);

    for (nonce, count) in [4_u64, 7, 10, 13].into_iter().enumerate() {
        let block = BLOCK + nonce as u64;
        let (pubkey, log) = proof_registration(count, nonce as u16, block);

        fixture
            .processor
            .process_logs_from_fork_block(vec![log], true, block, Some(BLOCK))
            .unwrap();

        let stored = fixture.db.get_share_pubkeys_for_validator(&pubkey).unwrap();
        assert_eq!(stored.len(), count as usize);
        assert_eq!(fixture.index_sync_rx.try_recv().unwrap(), pubkey);
        assert!(fixture.index_sync_rx.try_recv().is_err());
    }
}

#[test]
fn proof_registration_below_first_proof_block_is_rejected() {
    check_registration(proof_registration(4, 0, BLOCK), Some(BLOCK + 1), false);
    check_registration(proof_registration(4, 0, BLOCK), None, false);
}

#[test]
fn proof_registration_at_first_proof_block_is_accepted() {
    check_registration(proof_registration(4, 0, BLOCK), Some(BLOCK), true);
}

#[test]
fn blockless_local_registrations_use_the_legacy_layout() {
    for hash in [Some(B256::ZERO), None] {
        let mut fixture = registry(4);
        let (proof_key, mut proof) = proof_registration(4, 0, BLOCK);
        let (legacy_key, mut legacy) = legacy_registration(1, BLOCK);
        for log in [&mut proof, &mut legacy] {
            log.block_hash = hash;
            log.block_number = None;
        }

        fixture
            .processor
            .process_logs(vec![proof, legacy], false, BLOCK)
            .unwrap();

        assert!(
            fixture
                .db
                .get_share_pubkeys_for_validator(&proof_key)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fixture
                .db
                .get_share_pubkeys_for_validator(&legacy_key)
                .unwrap()
                .len(),
            4
        );
        assert_eq!(fixture.index_sync_rx.try_recv().unwrap(), legacy_key);
        assert!(fixture.index_sync_rx.try_recv().is_err());
        assert_eq!(fixture.db.get_nonce_for_owner(OWNER).unwrap(), Some(1));
    }
}

/// One historical batch with registrations on both sides of the fork block.
#[test]
fn batch_crossing_first_proof_block_applies_each_rule_to_its_block() {
    const FORK_BLOCK: u64 = BLOCK + 1;
    let mut fixture = registry(7);
    // Every registration uses up a nonce, stored or not. The proof helper derives its keys
    // from the committee size, so the two proof registrations differ in size.
    let (a, a_log) = legacy_registration(0, BLOCK);
    let (b, b_log) = proof_registration(4, 1, BLOCK);
    let (c, c_log) = legacy_registration(2, FORK_BLOCK);
    let (d, d_log) = proof_registration(7, 3, FORK_BLOCK);
    let mut logs = vec![a_log, b_log, c_log, d_log];
    for (index, log) in logs.iter_mut().enumerate() {
        log.log_index = Some(index as u64);
    }

    fixture
        .processor
        .process_logs_from_fork_block(logs, false, FORK_BLOCK, Some(FORK_BLOCK))
        .unwrap();

    let shares = [a, b, c, d].map(|key| {
        let stored = fixture.db.get_share_pubkeys_for_validator(&key).unwrap();
        stored.len()
    });
    assert_eq!(shares, [4, 0, 0, 7]);
    let queued: Vec<_> = std::iter::from_fn(|| fixture.index_sync_rx.try_recv().ok()).collect();
    assert_eq!(queued, [a, d]);
    assert_eq!(fixture.db.get_nonce_for_owner(OWNER).unwrap(), Some(3));
    assert_eq!(fixture.db.state().get_last_processed_block(), FORK_BLOCK);
}
