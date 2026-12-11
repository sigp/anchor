use std::{
    fmt::Display,
    fs::{File, TryLockError, create_dir_all},
    path::PathBuf,
};

use ssv_network_config::SsvNetworkConfig;
use thiserror::Error;

/// The default Data directory, relative to the users home directory
const DEFAULT_ROOT_DIR: &str = ".anchor";

#[derive(Debug)]
pub struct DataDir {
    path: PathBuf,
    _lock_file: File,
}

#[derive(Error, Debug)]
pub enum DataDirError {
    #[error("Failed to create data directory: {0}")]
    Create(#[from] std::io::Error),
    #[error("Failed to lock data directory, is another instance running? {0}")]
    Locked(#[from] TryLockError),
}

impl DataDir {
    pub fn new(path: PathBuf) -> Result<Self, DataDirError> {
        create_dir_all(&path)?;

        let lock_file = File::create(path.join(".lock"))?;
        // The file will remain locked until the `File` value is dropped. Therefore it serves as our
        // lock guard, and no other Anchor instance can access the data dir as long as we hold the
        // resulting `DataDir`.
        lock_file.try_lock()?;

        let ret = DataDir {
            path,
            _lock_file: lock_file,
        };

        create_dir_all(ret.network_dir().path)?;

        Ok(ret)
    }

    pub fn default_for_network(ssv_network: &SsvNetworkConfig) -> Result<Self, DataDirError> {
        Self::new(
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(DEFAULT_ROOT_DIR)
                .join(
                    ssv_network
                        .eth2_network
                        .config
                        .config_name
                        .as_deref()
                        .unwrap_or("custom"),
                ),
        )
    }

    pub fn public_key_file(&self) -> PathBuf {
        self.path.join("public_key.txt")
    }

    pub fn unencrypted_private_key_file(&self) -> PathBuf {
        self.path.join("unencrypted_private_key.txt")
    }

    pub fn encrypted_private_key_file(&self) -> PathBuf {
        self.path.join("encrypted_private_key.json")
    }

    pub fn registry_database_file(&self, network: &SsvNetworkConfig) -> Result<PathBuf, String> {
        Ok(self.path.join(network.registry_db_filename("anchor_db")?))
    }

    pub fn slashing_database_file(&self) -> PathBuf {
        self.path.join("slashing_protection.sqlite")
    }

    pub fn network_dir(&self) -> NetworkDir {
        NetworkDir {
            path: self.path.join("network"),
        }
    }

    pub fn default_logs_dir(&self) -> PathBuf {
        self.path.join("logs")
    }

    /// Directory holding `builder_definitions.yml`, created on first use by Lighthouse's
    /// `BuilderStore`. The datadir root, mirroring Lighthouse's placement of the file directly
    /// in its validators dir.
    pub fn builder_definitions_dir(&self) -> PathBuf {
        self.path.clone()
    }
}

impl Display for DataDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.path.display())
    }
}

#[derive(Debug, Clone)]
pub struct NetworkDir {
    path: PathBuf,
}

impl NetworkDir {
    pub fn key_file(&self) -> PathBuf {
        self.path.join("key")
    }

    pub fn enr_file(&self) -> PathBuf {
        self.path.join("enr.dat")
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn registry_database_follows_the_hoodi_chain_and_contract_across_config_loaders() {
        let root = TempDir::new().unwrap();
        let dir = DataDir::new(root.path().to_owned()).unwrap();
        let legacy = root.path().join("anchor_db.sqlite");
        let hoodi = SsvNetworkConfig::constant("hoodi").unwrap().unwrap();

        assert_eq!(
            dir.registry_database_file(&hoodi).unwrap(),
            root.path()
                .join("anchor_db-80b1d93d1b27d0c2f6bf11f8a29337537de575d2.sqlite")
        );
        for name in ["mainnet", "holesky", "sepolia"] {
            let network = SsvNetworkConfig::constant(name).unwrap().unwrap();
            assert_eq!(
                dir.registry_database_file(&network).unwrap(),
                legacy,
                "{name}"
            );
            assert_eq!(
                network.registry_db_filename("keysplit").unwrap(),
                "keysplit.sqlite"
            );
        }

        let custom = TempDir::new().unwrap();
        let replacement = hoodi.ssv_contract.to_string();
        let replacement_path = dir.registry_database_file(&hoodi).unwrap();
        let cases = [
            ("hoodi", "hoodi", replacement.as_str(), &replacement_path),
            (
                "alternate-name",
                "hoodi",
                replacement.as_str(),
                &replacement_path,
            ),
            (
                "hoodi",
                "hoodi",
                "0x58410Bef803ECd7E63B23664C586A6DB72DAf59c",
                &legacy,
            ),
            (
                "hoodi-stage",
                "hoodi",
                "0xA1563c18f5d95E82c5BA0512416722EA8243Ae27",
                &legacy,
            ),
            ("hoodi", "sepolia", replacement.as_str(), &legacy),
        ];
        for (name, chain, address, expected) in cases {
            for (file, value) in [
                ("ssv_network_name.txt", name),
                ("ssv_eth_network.txt", chain),
                ("ssv_contract_address.txt", address),
                ("ssv_contract_block.txt", "4186799"),
                ("ssv_domain_type.txt", "00000505"),
            ] {
                std::fs::write(custom.path().join(file), value).unwrap();
            }
            let network = SsvNetworkConfig::load(custom.path().to_owned()).unwrap();
            assert_eq!(
                &dir.registry_database_file(&network).unwrap(),
                expected,
                "{name} {chain} {address}"
            );
        }
        assert!(!legacy.exists());
    }

    #[test]
    fn test_lock() {
        let dir = TempDir::new().expect("Failed to create temp dir");
        let one = DataDir::new(dir.path().to_path_buf()).expect("Failed to create data dir");
        let two = DataDir::new(dir.path().to_path_buf());
        assert!(matches!(
            two,
            Err(DataDirError::Locked(TryLockError::WouldBlock))
        ));
        drop(one);
        DataDir::new(dir.path().to_path_buf())
            .expect("Should be able to create data dir after lock is released");
    }
}
