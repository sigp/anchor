use std::{fs, path::Path};

use database::{FeeRecipientChange, FeeRecipientCheckpoint, NetworkDatabase, PendingStateUpdates};
use global_config::{GlobalConfig, GlobalFlags};
use openssl::{pkey::Public, rsa::Rsa};
use slashing_protection::{InvalidBlock, NotSafe, Safe, SlashingDatabase};
use ssv_types::{Operator, OperatorId};
use types::{Address, Hash256, Slot};

use crate::key::read_or_generate_private_key;

fn hoodi_config(path: &Path, testnet: Option<&Path>) -> GlobalConfig {
    GlobalConfig::try_from(&GlobalFlags {
        data_dir: Some(path.to_owned()),
        testnet_dir: testnet.map(Path::to_owned),
        network: "hoodi".into(),
        debug_level: tracing::Level::INFO,
    })
    .unwrap()
}

fn record_registry_progress(db: &NetworkDatabase, key: &Rsa<Public>, id: OperatorId, block: u64) {
    let owner = Address::repeat_byte(1);
    let mut conn = db.connection().unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = PendingStateUpdates::default();
    let operator = Operator::new_with_pubkey(key.clone(), id, owner);
    db.insert_operator_tx(&operator, &tx, &mut pending).unwrap();
    db.processed_block_tx(block, None, &tx, &mut pending)
        .unwrap();
    tx.commit().unwrap();
    db.publish_pending_state_updates(pending);
    drop(conn);

    db.commit_fee_recipient_range(
        None,
        FeeRecipientCheckpoint {
            block_number: block,
            block_hash: [1; 32],
            block_timestamp: block,
        },
        &[FeeRecipientChange {
            block_number: block - 1,
            block_timestamp: block - 1,
            log_index: 0,
            owner,
            recipient: Address::repeat_byte(2),
        }],
    )
    .unwrap();
}

/// A node with a cursor past the new deployment must build a separate roster, even though both
/// registries use the same network name and the same operator key.
#[test]
fn hoodi_registry_replacement_retains_signing_history_and_restarts_at_its_own_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let config = hoodi_config(temp.path(), None);
    let dir = &config.data_dir;
    let deployment = config.ssv_network.ssv_contract_block;
    let legacy_path = temp.path().join("anchor_db.sqlite");
    let private = read_or_generate_private_key(dir, None, None).unwrap();
    let key = Rsa::public_key_from_pem(&private.public_key_to_pem().unwrap()).unwrap();
    let legacy = NetworkDatabase::new(&legacy_path, &key, "hoodi").unwrap();
    record_registry_progress(&legacy, &key, OperatorId(42), deployment + 100);
    drop(legacy);
    let legacy_bytes = fs::read(&legacy_path).unwrap();

    let validator = bls::Keypair::random().pk.compress();
    let slot = Slot::new(42);
    let signed = Hash256::repeat_byte(1);
    let slashing = SlashingDatabase::create(&dir.slashing_database_file()).unwrap();
    slashing.register_validator(validator).unwrap();
    assert_eq!(
        slashing.check_and_insert_block_signing_root(&validator, slot, signed.into()),
        Ok(Safe::Valid)
    );
    drop(slashing);

    let path = dir.registry_database_file(&config.ssv_network).unwrap();
    let replacement = NetworkDatabase::new(&path, &key, "hoodi").unwrap();
    assert_eq!(replacement.registry_progress().unwrap(), (0, None));
    assert!(replacement.state().get_all_operators().is_empty());
    assert_eq!(replacement.fee_recipient_checkpoint().unwrap(), None);
    record_registry_progress(&replacement, &key, OperatorId(1), deployment);
    drop(replacement);
    drop(config);

    // Restart through an equivalent --testnet-dir with both populated databases present.
    let custom = tempfile::tempdir().unwrap();
    for (file, value) in [
        ("ssv_network_name.txt", "hoodi"),
        ("ssv_eth_network.txt", "hoodi"),
        (
            "ssv_contract_address.txt",
            "0x80b1D93D1b27d0C2f6Bf11F8A29337537De575d2",
        ),
        ("ssv_contract_block.txt", "4186799"),
        ("ssv_domain_type.txt", "00000505"),
        ("glamsterdam_epoch.txt", "143616"),
    ] {
        fs::write(custom.path().join(file), value).unwrap();
    }
    let restarted = hoodi_config(temp.path(), Some(custom.path()));
    let dir = &restarted.data_dir;
    let reopened_key = read_or_generate_private_key(dir, None, None).unwrap();
    assert_eq!(
        private.public_key_to_der().unwrap(),
        reopened_key.public_key_to_der().unwrap()
    );
    let path = dir.registry_database_file(&restarted.ssv_network).unwrap();
    let db = NetworkDatabase::new(&path, &key, "hoodi").unwrap();
    assert_eq!(db.state().get_last_processed_block(), deployment);
    assert_eq!(db.state().get_own_id(), Some(OperatorId(1)));
    assert_eq!(
        db.fee_recipient_checkpoint().unwrap().unwrap().block_number,
        deployment
    );
    assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
    let slashing = SlashingDatabase::open(&dir.slashing_database_file()).unwrap();
    assert_eq!(
        slashing.check_and_insert_block_signing_root(&validator, slot, signed.into()),
        Ok(Safe::SameData)
    );
    assert!(matches!(
        slashing.check_and_insert_block_signing_root(
            &validator,
            slot,
            Hash256::repeat_byte(2).into()
        ),
        Err(NotSafe::InvalidBlock(InvalidBlock::DoubleBlockProposal(_)))
    ));
}
