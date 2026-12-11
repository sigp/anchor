use std::{path::Path, sync::Arc};

use bls::SecretKey;
use database::NetworkDatabase;
use eth::SsvEventSyncer;
use global_config::GlobalConfig;
use openssl::{pkey::Public, rsa::Rsa};

use crate::{KeyShare, KeysplitError, Manual, Onchain, cli::SharedKeygenOptions, split_key};

/// A single successfully split validator key. Contains a Vec of the key shares ([`KeyShare`] or
/// [`EncryptedKeyShare`]) and the nonce needed to sign the shares.
pub struct Split<T> {
    pub key_shares: Vec<T>,
    pub nonce: u64,
}

// Split the key with manually input nonce value and rsa public keys
pub fn manual_split<'a>(
    manual: Manual,
    secret_keys: impl IntoIterator<Item = &'a SecretKey>,
) -> Result<Vec<Split<KeyShare>>, KeysplitError> {
    // Make sure num operators == num keys
    if manual.shared.operators.0.len() != manual.public_keys.len() {
        return Err(KeysplitError::InvalidKeyLen(
            "Number of keys does not match number of operators".to_string(),
        ));
    }

    create_keyshares_for_keys(
        manual.nonce,
        &manual.shared,
        secret_keys,
        &manual.public_keys,
    )
}

// Split the key using onchain data. This takes human error out of the equation and utilizes data
// scrapped from the chain to input the correct operator public keys and owner nonce
pub fn onchain_split<'a>(
    onchain: Onchain,
    global_config: GlobalConfig,
    secret_keys: impl IntoIterator<Item = &'a SecretKey>,
) -> Result<Vec<Split<KeyShare>>, KeysplitError> {
    // Construct DB and perform sync
    let network_name = global_config.ssv_network.network_name.as_str();
    let filename = global_config
        .ssv_network
        .registry_db_filename("keysplit")
        .map_err(KeysplitError::Database)?;
    let db = build_db(network_name, Path::new(&filename));
    let mut syncer =
        SsvEventSyncer::new_keysplit(db.clone(), onchain.rpc, global_config.ssv_network);

    // Block on the sync, we cannot proceed until this is finished and this prevents refactoring the
    // entire application into async
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| KeysplitError::Misc(format!("Failed to create a new tokio runtime: {e}")))?;
    runtime.block_on(async { syncer.keysplit_sync().await });

    let public_keys = db
        .get_keys_for_operators(&onchain.shared.operators.0)
        .map_err(|_| {
            KeysplitError::InvalidOperator("One or more operators do not exist".to_string())
        })?;

    let nonce = match db.get_nonce_for_owner(onchain.shared.owner) {
        Ok(Some(n)) => n + 1,
        Ok(None) => 0,
        Err(e) => {
            return Err(KeysplitError::Database(format!(
                "Failed to fetch nonce: {e}"
            )));
        }
    };

    create_keyshares_for_keys(nonce, &onchain.shared, secret_keys, &public_keys)
}

fn create_keyshares_for_keys<'a>(
    nonce: u64,
    shared: &SharedKeygenOptions,
    secret_keys: impl IntoIterator<Item = &'a SecretKey>,
    public_keys: &[Rsa<Public>],
) -> Result<Vec<Split<KeyShare>>, KeysplitError> {
    secret_keys
        .into_iter()
        .enumerate()
        .map(|(i, secret_key)| {
            create_keyshares_for_key(nonce + i as u64, shared, secret_key, public_keys)
        })
        .collect()
}

fn create_keyshares_for_key(
    nonce: u64,
    shared: &SharedKeygenOptions,
    secret_key: &SecretKey,
    public_keys: &[Rsa<Public>],
) -> Result<Split<KeyShare>, KeysplitError> {
    // Split the secret key into N shares
    let split_keys = split_key(shared, secret_key)?;

    // With each keyshare, zip it with its corresponding rsa public key
    Ok(Split {
        key_shares: split_keys
            .into_iter()
            .zip(public_keys.iter())
            .map(|(split_key, rsa)| KeyShare {
                id: u64::from(split_key.0),
                public_key: rsa.clone(),
                keyshare: split_key.1,
            })
            .collect(),
        nonce,
    })
}

// Build a network database for the keysplit
fn build_db(network_name: &str, path: &Path) -> Arc<NetworkDatabase> {
    // We do not care about the public key here, so just generate a random one to prevent having to
    // use option
    let rsa = Rsa::generate(2048).expect("Keygen will not fail");
    let public_key =
        Rsa::from_public_components(rsa.n().to_owned().unwrap(), rsa.e().to_owned().unwrap())
            .expect("Keygen will not fail");
    Arc::new(
        NetworkDatabase::new(path, &public_key, network_name)
            .expect("Database construction will not fail"),
    )
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use global_config::GlobalFlags;
    use types::Address;

    use super::*;

    /// Model the same operator ID assigned a different RSA key in the replacement registry.
    #[test]
    fn hoodi_keysplit_reopens_registry_specific_operator_keys_and_owner_nonces() {
        let root = tempfile::tempdir().unwrap();
        let flags = GlobalFlags {
            data_dir: Some(root.path().join("node")),
            testnet_dir: None,
            network: "hoodi".into(),
            debug_level: tracing::Level::INFO,
        };
        let config = GlobalConfig::try_from(&flags).unwrap();
        let network = &config.ssv_network;
        let owner = Address::repeat_byte(1);
        let id = 1u64;
        let seed = |db: &NetworkDatabase, nonce: u64| {
            let key = Rsa::generate(2048).unwrap();
            let pem = key.public_key_to_pem().unwrap();
            let conn = db.connection().unwrap();
            conn.execute(
                "INSERT INTO operators (operator_id, public_key, owner_address) VALUES (?1, ?2, ?3)",
                (id, STANDARD.encode(&pem), owner.to_string()),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO owners (owner, nonce) VALUES (?1, ?2)",
                (owner.to_string(), nonce),
            )
            .unwrap();
            pem
        };

        let legacy_path = root.path().join("keysplit.sqlite");
        let legacy = build_db(&network.network_name, &legacy_path);
        let old_key = seed(&legacy, 12);
        drop(legacy);

        let path = root
            .path()
            .join(network.registry_db_filename("keysplit").unwrap());
        assert_eq!(
            path,
            root.path()
                .join("keysplit-80b1d93d1b27d0c2f6bf11f8a29337537de575d2.sqlite")
        );
        let replacement = build_db(&network.network_name, &path);
        assert!(replacement.get_keys_for_operators([&id]).is_err());
        assert_eq!(replacement.get_nonce_for_owner(owner).unwrap(), None);
        let new_key = seed(&replacement, 0);
        drop(replacement);

        drop(config);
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
            std::fs::write(custom.path().join(file), value).unwrap();
        }
        let config = GlobalConfig::try_from(&GlobalFlags {
            testnet_dir: Some(custom.path().to_owned()),
            ..flags
        })
        .unwrap();
        let network = &config.ssv_network;
        let custom_path = root
            .path()
            .join(network.registry_db_filename("keysplit").unwrap());
        for (path, key, nonce) in [(&custom_path, &new_key, 0), (&legacy_path, &old_key, 12)] {
            let db = build_db(&network.network_name, path);
            let keys = db.get_keys_for_operators([&id]).unwrap();
            assert_eq!(&keys[0].public_key_to_pem().unwrap(), key);
            assert_eq!(db.get_nonce_for_owner(owner).unwrap(), Some(nonce));
        }
    }
}
