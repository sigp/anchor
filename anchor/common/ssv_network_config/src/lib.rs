use std::{
    collections::BTreeMap,
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    str::FromStr,
};

use alloy::primitives::{Address, address};
use enr::{CombinedKey, Enr};
use eth2_network_config::Eth2NetworkConfig;
// Re-export fork types for convenience
pub use fork::{ALAN_TOPIC_PREFIX, FORK_PREPARATION_EPOCHS, Fork, ForkConfig, ForkSchedule};
use serde::Deserialize;
use ssv_types::domain_type::DomainType;
use types::{Epoch, EthSpecId, GasLimitSchedule, GnosisEthSpec, MainnetEthSpec, MinimalEthSpec};

/// Immutable name of an SSV network (e.g., "mainnet", "holesky").
///
/// This represents the network identity that is constant throughout the network's lifetime.
/// It identifies which SSV network we're connected to.
///
/// For built-in networks (mainnet, holesky, hoodi, sepolia), the name matches the network name.
/// For custom networks loaded via `--testnet-dir`, the name comes from `ssv_network_name.txt`.
pub type SsvNetworkName = String;

/// Configuration for a single fork as stored in the YAML file.
/// This is separate from `fork::ForkConfig` which uses typed `Epoch` and `DomainType`.
#[derive(Debug, Deserialize)]
struct ForkConfigYaml {
    epoch: u64,
    domain_type: String,
}

/// Type alias for deserializing fork schedule from YAML configuration files.
/// The YAML file maps fork names directly to their configuration.
type ForkScheduleFile = std::collections::HashMap<Fork, ForkConfigYaml>;

const GAS_LIMIT_SCHEDULE_FILE: &str = "ssv_gas_limit_schedule.yaml";
const ETH_NETWORK_FILE: &str = "ssv_eth_network.txt";
const HOODI_CHAIN_ID: u64 = 560_048;
// This registry owns its cache filenames even if the built-in preset changes again.
const HOODI_REPLACEMENT_REGISTRY: Address = address!("80b1D93D1b27d0C2f6Bf11F8A29337537De575d2");

macro_rules! include_str_for_net {
    ($network:ident, $file:literal) => {
        include_str!(concat!(
            "../built_in_network_configs/",
            stringify!($network),
            "/",
            $file
        ))
    };
}

macro_rules! get_hardcoded {
    ($network:ident) => {
        (
            include_str_for_net!($network, "ssv_boot_enr.yaml"),
            include_str_for_net!($network, "ssv_contract_address.txt"),
            include_str_for_net!($network, "ssv_contract_block.txt"),
            include_str_for_net!($network, "ssv_domain_type.txt"),
            include_str_for_net!($network, "ssv_fork_schedule.yaml"),
        )
    };
}

#[derive(Clone, Debug)]
pub struct SsvNetworkConfig {
    pub eth2_network: Eth2NetworkConfig,
    pub ssv_boot_nodes: Option<Vec<Enr<CombinedKey>>>,
    pub ssv_contract: Address,
    pub ssv_contract_block: u64,
    /// SSV Glamsterdam fork epoch. This is a separate value from the beacon fork epoch.
    pub glamsterdam_epoch: Option<u64>,
    pub fork_schedule: ForkSchedule,
    /// SSV defaults for Gloas proposer preferences, indexed by proposal epoch.
    pub gas_limit_schedule: GasLimitSchedule,
    /// SSV network name (immutable identifier).
    pub network_name: SsvNetworkName,
}

impl SsvNetworkConfig {
    /// Public Hoodi's replacement registry reuses operator IDs. Keep its on-disk caches
    /// separate from the retired registry, including when both use the same data directory.
    pub fn registry_db_filename(&self, stem: &str) -> Result<String, String> {
        if self.ssv_contract == HOODI_REPLACEMENT_REGISTRY {
            let network = &self.eth2_network;
            let spec = match network.eth_spec_id()? {
                EthSpecId::Mainnet => network.chain_spec::<MainnetEthSpec>(),
                EthSpecId::Minimal => network.chain_spec::<MinimalEthSpec>(),
                EthSpecId::Gnosis => network.chain_spec::<GnosisEthSpec>(),
            }?;
            if spec.deposit_chain_id == HOODI_CHAIN_ID {
                return Ok(format!("{stem}-{:x}.sqlite", self.ssv_contract));
            }
        }
        Ok(format!("{stem}.sqlite"))
    }

    pub fn constant(name: &str) -> Result<Option<Self>, String> {
        let (enr_yaml, address, block, domain_type, fork_schedule_yaml) = match name {
            "mainnet" => get_hardcoded!(mainnet),
            "holesky" => get_hardcoded!(holesky),
            "hoodi" => get_hardcoded!(hoodi),
            "sepolia" => get_hardcoded!(sepolia),
            _ => return Ok(None),
        };
        let Some(eth2_network) = Eth2NetworkConfig::constant(name)? else {
            return Ok(None);
        };
        let ssv_domain_type: DomainType = domain_type
            .parse()
            .map_err(|e| format!("Unable to parse built-in domain type: {e}"))?;
        let fork_schedule_file: ForkScheduleFile = serde_yaml::from_str(fork_schedule_yaml)
            .map_err(|e| format!("Unable to parse built-in fork schedule: {e}"))?;
        let fork_schedule = Self::parse_fork_schedule(fork_schedule_file, ssv_domain_type, name)?;
        let gas_limit_schedule =
            validate_gas_limit_schedule(eth2_network.config.gas_limit_schedule.clone())
                .map_err(|e| format!("Invalid built-in gas limit schedule for {name}: {e}"))?;
        Ok(Some(Self {
            eth2_network,
            ssv_boot_nodes: Some(
                serde_yaml::from_str(enr_yaml).map_err(|_| "Unable to parse built-in yaml!")?,
            ),
            ssv_contract: address
                .parse()
                .map_err(|_| "Unable to parse built-in address!")?,
            ssv_contract_block: block
                .parse()
                .map_err(|_| "Unable to parse built-in block!")?,
            glamsterdam_epoch: match name {
                "hoodi" => Some(143_616),
                "sepolia" => Some(353_024),
                _ => None,
            },
            fork_schedule,
            gas_limit_schedule,
            network_name: SsvNetworkName::from(name),
        }))
    }

    pub fn load(base_dir: PathBuf) -> Result<Self, String> {
        let ssv_boot_nodes_path = base_dir.join("ssv_boot_enr.yaml");
        let ssv_boot_nodes = ssv_boot_nodes_path
            .exists()
            .then(|| {
                File::open(&ssv_boot_nodes_path)
                    .map_err(|e| format!("Unable to read {ssv_boot_nodes_path:?}: {e}"))
                    .and_then(|f| {
                        serde_yaml::from_reader(f)
                            .map_err(|e| format!("Unable to parse {ssv_boot_nodes_path:?}: {e}"))
                    })
            })
            .transpose()?;

        // Load domain type (required) - this is the baseline domain type for Alan fork
        let ssv_domain_type: DomainType = read(&base_dir.join("ssv_domain_type.txt"))?;

        // Load SSV network name (required) - used for topic prefixes
        let network_name: String = read(&base_dir.join("ssv_network_name.txt"))?;

        // Load fork schedule from YAML file, or use default if not present
        let fork_schedule_path = base_dir.join("ssv_fork_schedule.yaml");
        let fork_schedule = if fork_schedule_path.exists() {
            let file = File::open(&fork_schedule_path)
                .map_err(|e| format!("Unable to read {fork_schedule_path:?}: {e}"))?;
            let schedule_file: ForkScheduleFile = serde_yaml::from_reader(file)
                .map_err(|e| format!("Unable to parse {fork_schedule_path:?}: {e}"))?;
            Self::parse_fork_schedule(schedule_file, ssv_domain_type, &network_name)?
        } else {
            // Default to Alan fork only if no schedule file exists
            ForkSchedule::new(Fork::Alan, ssv_domain_type, &network_name)
        };

        let epoch_path = base_dir.join("glamsterdam_epoch.txt");
        let glamsterdam_epoch = match std::fs::read_to_string(&epoch_path) {
            Ok(value) => Some(
                value
                    .trim()
                    .parse()
                    .map_err(|e| format!("Invalid {epoch_path:?}: {e}"))?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("Unable to read {epoch_path:?}: {e}")),
        };

        // Load eth2 network config
        let eth2_network = Self::load_eth2_network_config(&base_dir)?;
        let gas_limit_schedule_path = base_dir.join(GAS_LIMIT_SCHEDULE_FILE);
        let gas_limit_schedule = match File::open(&gas_limit_schedule_path) {
            Ok(file) => serde_yaml::from_reader(file)
                .map_err(|e| e.to_string())
                .and_then(validate_gas_limit_schedule)
                .map_err(|e| format!("Invalid {gas_limit_schedule_path:?}: {e}"))?,
            // A directory on a built-in chain inherits that chain's bundled schedule, as
            // `constant` does. A directory with its own chain config has no default.
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if base_dir.join(ETH_NETWORK_FILE).exists() {
                    validate_gas_limit_schedule(eth2_network.config.gas_limit_schedule.clone())
                        .map_err(|e| format!("Invalid built-in gas limit schedule: {e}"))?
                } else {
                    GasLimitSchedule::default()
                }
            }
            Err(e) => return Err(format!("Unable to read {gas_limit_schedule_path:?}: {e}")),
        };

        Ok(Self {
            ssv_boot_nodes,
            ssv_contract: read(&base_dir.join("ssv_contract_address.txt"))?,
            ssv_contract_block: read(&base_dir.join("ssv_contract_block.txt"))?,
            eth2_network,
            glamsterdam_epoch,
            fork_schedule,
            gas_limit_schedule,
            network_name: SsvNetworkName::from(network_name),
        })
    }

    /// Parse fork schedule file into ForkSchedule.
    ///
    /// The YAML file contains non-Alan forks with their epochs and domain types.
    /// Alan fork is always added at epoch 0 with the baseline domain type.
    fn parse_fork_schedule(
        forks: ForkScheduleFile,
        baseline_domain_type: DomainType,
        network_name: &str,
    ) -> Result<ForkSchedule, String> {
        let mut configs = BTreeMap::new();

        // Alan is always at epoch 0 with the baseline domain type
        configs.insert(Fork::Alan, (Epoch::new(0), baseline_domain_type));

        // Add forks from YAML file
        for (fork, yaml_config) in forks {
            let domain_type: DomainType = yaml_config
                .domain_type
                .parse()
                .map_err(|e| format!("Invalid domain type for fork {fork}: {e}"))?;
            configs.insert(fork, (Epoch::new(yaml_config.epoch), domain_type));
        }

        ForkSchedule::from_fork_configs(configs, network_name)
    }

    /// Load eth2 network config from the testnet directory.
    ///
    /// If "ssv_eth_network.txt" exists, it specifies which built-in Ethereum network
    /// to use (e.g., "mainnet", "holesky"). Otherwise, loads the eth2 config from
    /// individual files in the directory.
    fn load_eth2_network_config(base_dir: &Path) -> Result<Eth2NetworkConfig, String> {
        let ssv_eth_network_path = base_dir.join(ETH_NETWORK_FILE);
        if ssv_eth_network_path.exists() {
            let eth_network_name: String = read(&ssv_eth_network_path)?;
            Eth2NetworkConfig::constant(&eth_network_name)?.ok_or_else(|| {
                format!("Hardcoded network '{eth_network_name}' specified in ssv_eth_network.txt is unknown")
            })
        } else {
            Eth2NetworkConfig::load(base_dir.to_path_buf())
        }
    }
}

fn validate_gas_limit_schedule(schedule: GasLimitSchedule) -> Result<GasLimitSchedule, String> {
    let entries = schedule.as_vec();
    if let Some(entry) = entries.iter().find(|entry| entry.gas_limit == 0) {
        return Err(format!("zero gas limit at epoch {}", entry.epoch));
    }
    if let Some(pair) = entries
        .windows(2)
        .find(|pair| pair[0].epoch == pair[1].epoch)
    {
        return Err(format!("duplicate epoch {}", pair[0].epoch));
    }
    Ok(schedule)
}

fn read<T: FromStr>(file: &Path) -> Result<T, String> {
    std::fs::read_to_string(file)
        .map_err(|e| format!("Unable to read {file:?}: {e}"))?
        .trim()
        .parse()
        .map_err(|_| format!("Unable to parse {file:?}"))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, io::Write, net::Ipv4Addr};

    use fork::ALAN_TOPIC_PREFIX;
    use tempfile::TempDir;

    use super::*;

    // Built-in network names
    const MAINNET: &str = "mainnet";
    const HOLESKY: &str = "holesky";
    const HOODI: &str = "hoodi";
    const SEPOLIA: &str = "sepolia";

    // Sepolia network configuration (go-ssv networkconfig/sepolia.go)
    const SEPOLIA_CONTRACT_ADDRESS: &str = "0x261419B48F36EdF420743E9f91bABF4856e76f99";
    const SEPOLIA_CONTRACT_BLOCK: u64 = 7795814;
    const SEPOLIA_DOMAIN_TYPE: DomainType = DomainType([0x00, 0x00, 0x05, 0x69]);
    const SEPOLIA_BOOT_NODE_IP4: Ipv4Addr = Ipv4Addr::new(35, 163, 92, 101);
    const SEPOLIA_BOOT_NODE_TCP4: u16 = 5002;
    const SEPOLIA_BOOT_NODE_UDP4: u16 = 4002;

    // Test network configuration
    const TEST_NETWORK_NAME: &str = "test-network";
    const TEST_CONTRACT_ADDRESS: &str = "0x38A4794cCEd47d3baf7370CcC43B560D3a1beEFA";
    const TEST_CONTRACT_BLOCK: &str = "123456";
    const TEST_DOMAIN_TYPE_STR: &str = "00000001";
    const TEST_DOMAIN_TYPE: DomainType = DomainType([0, 0, 0, 1]);
    const BOOLE_DOMAIN_TYPE: DomainType = DomainType([0, 0, 0, 2]);

    // Fork activation epochs for tests. Scenario epochs (just before / just after
    // activation) are derived inline at the use site.
    const ALAN_FORK_EPOCH: u64 = 0;
    const BOOLE_FORK_EPOCH: u64 = 100;
    const LARGE_BOOLE_EPOCH: u64 = 12500;

    /// Construct expected Boole topic prefix for a network.
    fn expected_boole_prefix(network: &str) -> String {
        format!("/ssv/{}/boole/", network)
    }

    /// Asserts that a config has a valid fork schedule with Alan at epoch 0.
    fn assert_valid_fork_schedule(config: &SsvNetworkConfig) {
        assert_eq!(
            config.fork_schedule.fork_epoch(Fork::Alan),
            Some(Epoch::new(ALAN_FORK_EPOCH)),
            "Alan must always be at epoch 0"
        );
    }

    /// Creates a minimal network config directory for testing.
    fn create_test_config_dir(fork_schedule_yaml: Option<&str>) -> TempDir {
        let dir = TempDir::new().unwrap();

        std::fs::write(
            dir.path().join("ssv_contract_address.txt"),
            TEST_CONTRACT_ADDRESS,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("ssv_contract_block.txt"),
            TEST_CONTRACT_BLOCK,
        )
        .unwrap();
        std::fs::write(dir.path().join("ssv_domain_type.txt"), TEST_DOMAIN_TYPE_STR).unwrap();
        std::fs::write(dir.path().join("ssv_network_name.txt"), TEST_NETWORK_NAME).unwrap();
        std::fs::write(dir.path().join("ssv_eth_network.txt"), MAINNET).unwrap();

        if let Some(yaml) = fork_schedule_yaml {
            let mut file =
                std::fs::File::create(dir.path().join("ssv_fork_schedule.yaml")).unwrap();
            file.write_all(yaml.as_bytes()).unwrap();
        }

        dir
    }

    // ==================== Built-in network config tests ====================

    #[test]
    fn test_constant_holesky_loads_valid_config() {
        // Act
        let config = SsvNetworkConfig::constant(HOLESKY).unwrap().unwrap();

        // Assert
        assert_valid_fork_schedule(&config);
    }

    #[test]
    fn test_constant_hoodi_matches_replacement_registry() {
        // Act
        let config = SsvNetworkConfig::constant(HOODI).unwrap().unwrap();

        // Assert
        assert_valid_fork_schedule(&config);
        assert_eq!(
            config.ssv_contract,
            "0x80b1D93D1b27d0C2f6Bf11F8A29337537De575d2"
                .parse::<Address>()
                .unwrap()
        );
        assert_eq!(config.ssv_contract_block, 4_186_799);
        assert_eq!(
            config.fork_schedule.domain_type(Fork::Alan),
            Some(DomainType([0, 0, 5, 5]))
        );
        assert_eq!(config.fork_schedule.fork_epoch(Fork::Boole), None);
    }

    #[test]
    fn keysplit_cache_uses_execution_chain_id_on_minimal_and_gnosis_presets() {
        fn check<E: types::EthSpec>(mut spec: types::ChainSpec) {
            let mut network = SsvNetworkConfig::constant(HOODI).unwrap().unwrap();
            for (chain_id, expected) in [
                (
                    560_048,
                    "keysplit-80b1d93d1b27d0c2f6bf11f8a29337537de575d2.sqlite",
                ),
                (1, "keysplit.sqlite"),
            ] {
                spec.deposit_chain_id = chain_id;
                network.eth2_network.config = types::Config::from_chain_spec::<E>(&spec);
                assert_eq!(network.registry_db_filename("keysplit").unwrap(), expected);
            }
        }
        check::<types::MinimalEthSpec>(types::ChainSpec::minimal());
        check::<types::GnosisEthSpec>(types::ChainSpec::gnosis());
    }

    #[test]
    fn unrecognized_preset_cannot_select_a_cache_for_the_replacement_registry() {
        let mut network = SsvNetworkConfig::constant(HOODI).unwrap().unwrap();
        network.eth2_network.config.preset_base = "unknown".into();
        assert!(network.registry_db_filename("keysplit").is_err());
    }

    #[test]
    fn test_constant_mainnet_loads_valid_config() {
        // Act
        let config = SsvNetworkConfig::constant(MAINNET).unwrap().unwrap();

        // Assert
        assert_valid_fork_schedule(&config);
    }

    #[test]
    fn test_constant_sepolia_loads_valid_config() {
        // Act
        let config = SsvNetworkConfig::constant(SEPOLIA).unwrap().unwrap();

        // Assert
        assert_valid_fork_schedule(&config);
    }

    #[test]
    fn test_constant_sepolia_matches_go_ssv_network_config() {
        // Act
        let config = SsvNetworkConfig::constant(SEPOLIA).unwrap().unwrap();

        // Assert
        assert_eq!(
            config.ssv_contract,
            SEPOLIA_CONTRACT_ADDRESS.parse::<Address>().unwrap()
        );
        assert_eq!(config.ssv_contract_block, SEPOLIA_CONTRACT_BLOCK);
        assert_eq!(
            config.fork_schedule.domain_type(Fork::Alan),
            Some(SEPOLIA_DOMAIN_TYPE)
        );
        assert_eq!(config.fork_schedule.fork_epoch(Fork::Boole), None);

        let boot_nodes = config.ssv_boot_nodes.unwrap();
        assert_eq!(boot_nodes.len(), 1);
        assert_eq!(boot_nodes[0].ip4(), Some(SEPOLIA_BOOT_NODE_IP4));
        assert_eq!(boot_nodes[0].tcp4(), Some(SEPOLIA_BOOT_NODE_TCP4));
        assert_eq!(boot_nodes[0].udp4(), Some(SEPOLIA_BOOT_NODE_UDP4));

        assert_eq!(
            config.eth2_network.config.config_name.as_deref(),
            Some(SEPOLIA)
        );
    }

    #[test]
    fn test_constant_networks_resolve_gloas_fork_epoch() {
        // Arrange
        let test_cases = [
            (HOODI, Some(Epoch::new(143616))),
            (SEPOLIA, Some(Epoch::new(353024))),
            (MAINNET, None),
        ];

        for (network, expected_epoch) in test_cases {
            // Act
            let config = SsvNetworkConfig::constant(network).unwrap().unwrap();
            let spec = config
                .eth2_network
                .chain_spec::<types::MainnetEthSpec>()
                .unwrap();

            // Assert
            assert_eq!(spec.gloas_fork_epoch, expected_epoch, "{network}");
        }
    }

    #[test]
    fn test_constant_networks_have_correct_network_names() {
        // Arrange & Act & Assert
        let test_cases = [
            (MAINNET, MAINNET),
            (HOLESKY, HOLESKY),
            (HOODI, HOODI),
            (SEPOLIA, SEPOLIA),
        ];

        for (network, expected_name) in test_cases {
            let config = SsvNetworkConfig::constant(network).unwrap().unwrap();
            assert_eq!(
                config.network_name.as_str(),
                expected_name,
                "Network {} should have name {}",
                network,
                expected_name
            );
        }
    }

    #[test]
    fn test_builtin_network_fork_domains_are_globally_unique() {
        let mut domains = HashMap::new();

        for network in [MAINNET, HOLESKY, HOODI, SEPOLIA] {
            let config = SsvNetworkConfig::constant(network).unwrap().unwrap();

            for &fork in Fork::all() {
                let Some(domain_type) = config.fork_schedule.domain_type(fork) else {
                    continue;
                };

                if let Some((previous_network, previous_fork)) = domains.get(&domain_type) {
                    panic!(
                        "Domain {} is shared by {previous_network}/{previous_fork} and \
                         {network}/{fork}; built-in network fork domains must be globally unique",
                        String::from(domain_type)
                    );
                }
                domains.insert(domain_type, (network, fork));
            }
        }
    }

    // ==================== Config loading tests ====================

    #[test]
    fn named_networks_select_the_ssv_glamsterdam_epoch() {
        for (network, expected) in [
            (HOODI, Some(143_616)),
            (SEPOLIA, Some(353_024)),
            (MAINNET, None),
            (HOLESKY, None),
        ] {
            let config = SsvNetworkConfig::constant(network).unwrap().unwrap();
            assert_eq!(config.glamsterdam_epoch, expected, "{network}");
        }
    }

    #[test]
    fn glamsterdam_epoch_is_optional() {
        let dir = create_test_config_dir(None);
        let load = || SsvNetworkConfig::load(dir.path().to_owned());
        assert_eq!(load().unwrap().glamsterdam_epoch, None);
        let path = dir.path().join("glamsterdam_epoch.txt");
        for epoch in [0, 14] {
            std::fs::write(&path, format!("{epoch}\n")).unwrap();
            assert_eq!(load().unwrap().glamsterdam_epoch, Some(epoch));
        }
        std::fs::write(path, "invalid").unwrap();
        assert!(load().is_err());
    }

    #[test]
    fn test_load_parses_fork_schedule_with_domain_types() {
        // Arrange
        let yaml = format!(
            r#"
boole:
  epoch: {}
  domain_type: "00000002"
"#,
            BOOLE_FORK_EPOCH
        );
        let dir = create_test_config_dir(Some(&yaml));

        // Act
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();

        // Assert - fork schedule contains every fork's epoch and domain type
        assert_eq!(
            config.fork_schedule.fork_epoch(Fork::Alan),
            Some(Epoch::new(ALAN_FORK_EPOCH))
        );
        assert_eq!(
            config.fork_schedule.fork_epoch(Fork::Boole),
            Some(Epoch::new(BOOLE_FORK_EPOCH))
        );
        assert_eq!(
            config.fork_schedule.domain_type(Fork::Alan),
            Some(TEST_DOMAIN_TYPE)
        );
        assert_eq!(
            config.fork_schedule.domain_type(Fork::Boole),
            Some(BOOLE_DOMAIN_TYPE)
        );
    }

    #[test]
    fn test_load_rejects_duplicate_fork_domains() {
        // Arrange
        let yaml = format!(
            r#"
boole:
  epoch: {}
  domain_type: "00000001"
"#,
            LARGE_BOOLE_EPOCH
        );
        let dir = create_test_config_dir(Some(&yaml));

        // Act
        let error = SsvNetworkConfig::load(dir.path().to_path_buf())
            .expect_err("fork domains must be unique");

        // Assert
        assert_eq!(
            error,
            "Fork boole reuses domain 00000001 already assigned to fork alan"
        );
    }

    #[test]
    fn test_load_with_empty_fork_schedule_only_has_alan() {
        // Arrange
        let dir = create_test_config_dir(Some("{}"));

        // Act
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();

        // Assert
        assert_eq!(
            config.fork_schedule.fork_epoch(Fork::Alan),
            Some(Epoch::new(ALAN_FORK_EPOCH))
        );
        assert_eq!(config.fork_schedule.fork_epoch(Fork::Boole), None);
        assert_eq!(
            config.fork_schedule.domain_type(Fork::Alan),
            Some(TEST_DOMAIN_TYPE)
        );
    }

    #[test]
    fn test_load_without_fork_schedule_file_defaults_to_alan_only() {
        // Arrange
        let dir = create_test_config_dir(None);

        // Act
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();

        // Assert
        assert_eq!(
            config.fork_schedule.fork_epoch(Fork::Alan),
            Some(Epoch::new(ALAN_FORK_EPOCH))
        );
        assert_eq!(config.fork_schedule.fork_epoch(Fork::Boole), None);
    }

    #[test]
    fn test_load_returns_error_on_invalid_yaml() {
        // Arrange
        let dir = create_test_config_dir(Some("this is not valid yaml: ["));

        // Act
        let result = SsvNetworkConfig::load(dir.path().to_path_buf());

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn test_load_rejects_malformed_gas_limit_schedule() {
        let dir = create_test_config_dir(None);
        let file = "ssv_gas_limit_schedule.yaml";
        std::fs::write(dir.path().join(file), "- EPOCH: [").unwrap();

        let Err(error) = SsvNetworkConfig::load(dir.path().to_path_buf()) else {
            panic!("malformed gas schedule must fail to load");
        };

        assert!(error.contains(file), "{error}");
    }

    #[test]
    fn test_builtin_gas_limit_schedules_match_ssv() {
        // SSV networkconfig at ssvlabs/ssv#3235 (d10528cc).
        for (network, activation) in [(HOODI, Epoch::new(143_616)), (SEPOLIA, Epoch::new(353_024))]
        {
            let config = SsvNetworkConfig::constant(network).unwrap().unwrap();
            let schedule = config.gas_limit_schedule;
            assert_eq!(
                schedule.as_vec().as_slice(),
                &[types::GasLimitScheduleEntry {
                    epoch: activation,
                    gas_limit: 200_000_000,
                }],
                "{network}"
            );
            assert_eq!(
                schedule.gas_limit_for_epoch(activation - 1),
                None,
                "{network}"
            );
            assert_eq!(
                schedule.gas_limit_for_epoch(activation),
                Some(200_000_000),
                "{network}"
            );
        }
        for network in [MAINNET, HOLESKY] {
            let config = SsvNetworkConfig::constant(network).unwrap().unwrap();
            assert!(config.gas_limit_schedule.is_empty(), "{network}");
        }
    }

    #[test]
    fn test_load_gas_limit_schedule_inherits_builtin_chain_unless_file_present() {
        let dir = create_test_config_dir(None);
        std::fs::write(dir.path().join("ssv_eth_network.txt"), HOODI).unwrap();
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();
        assert_eq!(
            config.gas_limit_schedule.as_vec().as_slice(),
            &[types::GasLimitScheduleEntry {
                epoch: Epoch::new(143_616),
                gas_limit: 200_000_000,
            }]
        );

        // An empty list opts out of the inherited schedule.
        let file = dir.path().join("ssv_gas_limit_schedule.yaml");
        std::fs::write(&file, "[]").unwrap();
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();
        assert!(config.gas_limit_schedule.is_empty());

        std::fs::write(
            &file,
            "- EPOCH: 8\n  GAS_LIMIT: 120000000\n- EPOCH: 4\n  GAS_LIMIT: 60000000\n",
        )
        .unwrap();
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();
        for (epoch, want) in [
            (3, None),
            (4, Some(60_000_000)),
            (7, Some(60_000_000)),
            (8, Some(120_000_000)),
            (143_616, Some(120_000_000)),
        ] {
            assert_eq!(
                config
                    .gas_limit_schedule
                    .gas_limit_for_epoch(Epoch::new(epoch)),
                want
            );
        }
    }

    #[test]
    fn test_load_gas_limit_schedule_ignores_own_chain_config_schedule() {
        let dir = create_test_config_dir(None);
        std::fs::remove_file(dir.path().join("ssv_eth_network.txt")).unwrap();
        // Hoodi's chain config carries a schedule, so an empty result means it was not inherited.
        Eth2NetworkConfig::constant(HOODI)
            .unwrap()
            .unwrap()
            .force_write_to_file(dir.path().to_path_buf())
            .unwrap();

        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();

        assert!(!config.eth2_network.config.gas_limit_schedule.is_empty());
        assert!(config.gas_limit_schedule.is_empty());
    }

    #[test]
    fn test_load_rejects_invalid_gas_limit_schedule_entries() {
        let dir = create_test_config_dir(None);
        let file = "ssv_gas_limit_schedule.yaml";
        for (yaml, problem) in [
            (
                "- EPOCH: 4\n  GAS_LIMIT: 60000000\n- EPOCH: 4\n  GAS_LIMIT: 120000000\n",
                "duplicate",
            ),
            ("- EPOCH: 4\n  GAS_LIMIT: 0\n", "zero"),
        ] {
            std::fs::write(dir.path().join(file), yaml).unwrap();
            let Err(error) = SsvNetworkConfig::load(dir.path().to_path_buf()) else {
                panic!("invalid gas schedule entries must fail to load");
            };
            assert!(error.contains(file) && error.contains(problem), "{error}");
        }
    }

    #[test]
    fn test_load_returns_error_when_network_name_file_missing() {
        // Arrange: Create config dir without ssv_network_name.txt
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("ssv_contract_address.txt"),
            TEST_CONTRACT_ADDRESS,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("ssv_contract_block.txt"),
            TEST_CONTRACT_BLOCK,
        )
        .unwrap();
        std::fs::write(dir.path().join("ssv_domain_type.txt"), TEST_DOMAIN_TYPE_STR).unwrap();
        std::fs::write(dir.path().join("ssv_eth_network.txt"), MAINNET).unwrap();

        // Act
        let result = SsvNetworkConfig::load(dir.path().to_path_buf());

        // Assert
        assert!(result.is_err());
        assert!(
            result.unwrap_err().contains("ssv_network_name.txt"),
            "Error should mention missing file"
        );
    }

    #[test]
    fn test_load_uses_network_name_from_file() {
        // Arrange
        let dir = create_test_config_dir(None);

        // Act
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();

        // Assert
        assert_eq!(config.network_name.as_str(), TEST_NETWORK_NAME);
        assert_eq!(
            Fork::Boole.topic_prefix(config.network_name.as_str()),
            expected_boole_prefix(TEST_NETWORK_NAME)
        );
    }

    // ==================== Topic prefix tests ====================

    #[test]
    fn test_topic_prefix_for_fork_alan_returns_legacy_prefix() {
        // Arrange
        let config = SsvNetworkConfig::constant(MAINNET).unwrap().unwrap();

        // Act
        let result = Fork::Alan.topic_prefix(config.network_name.as_str());

        // Assert
        assert_eq!(result, ALAN_TOPIC_PREFIX);
    }

    #[test]
    fn test_topic_prefix_for_fork_boole_returns_network_specific_prefix() {
        // Arrange & Act & Assert
        let test_cases = [
            (MAINNET, expected_boole_prefix(MAINNET)),
            (HOLESKY, expected_boole_prefix(HOLESKY)),
        ];

        for (network, expected_prefix) in test_cases {
            let config = SsvNetworkConfig::constant(network).unwrap().unwrap();
            let result = Fork::Boole.topic_prefix(config.network_name.as_str());
            assert_eq!(result, expected_prefix);
        }
    }

    /// Tests that topic prefix changes correctly based on active fork at different epochs.
    #[test]
    fn test_topic_prefix_changes_with_active_fork_at_epoch() {
        // Arrange
        let yaml = format!(
            r#"
boole:
  epoch: {}
  domain_type: "00000002"
"#,
            BOOLE_FORK_EPOCH
        );
        let dir = create_test_config_dir(Some(&yaml));
        let config = SsvNetworkConfig::load(dir.path().to_path_buf()).unwrap();
        let network_name = config.network_name.as_str();

        // Act & Assert: Before Boole activation - should use Alan prefix
        let active_fork = config
            .fork_schedule
            .active_fork(Epoch::new(ALAN_FORK_EPOCH));
        assert_eq!(active_fork.topic_prefix(network_name), ALAN_TOPIC_PREFIX);

        let active_fork = config
            .fork_schedule
            .active_fork(Epoch::new(BOOLE_FORK_EPOCH - 1));
        assert_eq!(active_fork.topic_prefix(network_name), ALAN_TOPIC_PREFIX);

        // Act & Assert: At and after Boole activation - should use Boole prefix
        let active_fork = config
            .fork_schedule
            .active_fork(Epoch::new(BOOLE_FORK_EPOCH));
        assert_eq!(
            active_fork.topic_prefix(network_name),
            expected_boole_prefix(TEST_NETWORK_NAME)
        );

        let active_fork = config
            .fork_schedule
            .active_fork(Epoch::new(BOOLE_FORK_EPOCH + 1));
        assert_eq!(
            active_fork.topic_prefix(network_name),
            expected_boole_prefix(TEST_NETWORK_NAME)
        );
    }

    // ==================== SsvNetworkName tests ====================

    #[test]
    fn test_topic_prefix_for_fork_works_with_network_name() {
        // Arrange
        const TESTNET: &str = "testnet";
        let network_name: SsvNetworkName = TESTNET.to_string();

        // Act & Assert
        assert_eq!(Fork::Alan.topic_prefix(&network_name), ALAN_TOPIC_PREFIX);
        assert_eq!(
            Fork::Boole.topic_prefix(&network_name),
            expected_boole_prefix(TESTNET)
        );
    }
}
