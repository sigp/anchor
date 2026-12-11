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

    pub fn registry_database_file(&self, network: &SsvNetworkConfig) -> PathBuf {
        self.path.join(network.registry_db_filename("anchor_db"))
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
    fn only_the_named_hoodi_preset_selects_the_replacement_database() {
        let root = TempDir::new().unwrap();
        let dir = DataDir::new(root.path().to_owned()).unwrap();
        let legacy = root.path().join("anchor_db.sqlite");
        let hoodi = SsvNetworkConfig::constant("hoodi").unwrap().unwrap();

        assert_eq!(
            dir.registry_database_file(&hoodi),
            root.path()
                .join("anchor_db-80b1d93d1b27d0c2f6bf11f8a29337537de575d2.sqlite")
        );
        for name in ["mainnet", "holesky", "sepolia"] {
            let network = SsvNetworkConfig::constant(name).unwrap().unwrap();
            assert_eq!(dir.registry_database_file(&network), legacy, "{name}");
            assert_eq!(network.registry_db_filename("keysplit"), "keysplit.sqlite");
        }

        // Even a custom configuration which copies the public Hoodi name and registry retains
        // its own existing database unless the operator explicitly switches to the named preset.
        let custom = TempDir::new().unwrap();
        for (name, value) in [
            ("ssv_network_name.txt", "hoodi".to_string()),
            ("ssv_eth_network.txt", "hoodi".to_string()),
            ("ssv_contract_address.txt", hoodi.ssv_contract.to_string()),
            (
                "ssv_contract_block.txt",
                hoodi.ssv_contract_block.to_string(),
            ),
            ("ssv_domain_type.txt", "00000505".to_string()),
        ] {
            std::fs::write(custom.path().join(name), value).unwrap();
        }
        let network = SsvNetworkConfig::load(custom.path().to_owned()).unwrap();
        assert_eq!(dir.registry_database_file(&network), legacy);
        assert_eq!(network.registry_db_filename("keysplit"), "keysplit.sqlite");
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
