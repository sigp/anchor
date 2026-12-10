use std::{
    net::{Ipv4Addr, Ipv6Addr},
    num::NonZeroU16,
    time::Duration,
};

use discv5::Enr;
use global_config::data_dir::NetworkDir;
use libp2p::Multiaddr;
use network_utils::listen_addr::{ListenAddr, ListenAddress};

/// This is a default network directory, but it will be overridden by the cli defaults.
const DEFAULT_NETWORK_DIR: &str = ".anchor/network";

pub const DEFAULT_IPV4_ADDRESS: Ipv4Addr = Ipv4Addr::UNSPECIFIED;
pub const DEFAULT_TCP_PORT: u16 = 13001;
pub const DEFAULT_DISC_PORT: u16 = 12001;
pub const DEFAULT_QUIC_PORT: u16 = 13002;

/// Configuration for setting up the p2p network.
#[derive(Clone)]
pub struct Config {
    /// Data directory where node's keyfile is stored
    pub network_dir: NetworkDir,

    /// IP addresses to listen on.
    pub listen_addresses: ListenAddress,

    /// The address to broadcast to peers about which address we are listening on. None indicates
    /// that no discovery address has been set in the CLI args.
    pub enr_address: (Option<Ipv4Addr>, Option<Ipv6Addr>),

    /// If the user wishes to set the ENR via CLI args, they may wish to disable discovery from
    /// updating the ENR at a later time. If this is set to true, the ENR will be fixed to the CLI
    /// parameters.
    pub disable_enr_auto_update: bool,

    /// The udp ipv4 port to broadcast to peers in order to reach back for discovery.
    pub enr_udp4_port: Option<NonZeroU16>,

    /// The quic ipv4 port to broadcast to peers in order to reach back for libp2p services.
    pub enr_quic4_port: Option<NonZeroU16>,

    /// The tcp ipv4 port to broadcast to peers in order to reach back for libp2p services.
    pub enr_tcp4_port: Option<NonZeroU16>,

    /// The udp ipv6 port to broadcast to peers in order to reach back for discovery.
    pub enr_udp6_port: Option<NonZeroU16>,

    /// The tcp ipv6 port to broadcast to peers in order to reach back for libp2p services.
    pub enr_tcp6_port: Option<NonZeroU16>,

    /// The quic ipv6 port to broadcast to peers in order to reach back for libp2p services.
    pub enr_quic6_port: Option<NonZeroU16>,

    /// List of nodes to initially connect to.
    pub boot_nodes_enr: Vec<Enr>,

    /// List of nodes to initially connect to, on Multiaddr format.
    pub boot_nodes_multiaddr: Vec<Multiaddr>,

    /// Disables gossipsub peer scoring altogether.
    pub disable_gossipsub_peer_scoring: bool,

    /// Disables gossipsub topic scoring and message rate calculations.
    pub disable_gossipsub_topic_scoring: bool,

    /// Disables the discovery protocol from starting.
    pub disable_discovery: bool,

    /// Disables quic support.
    pub disable_quic_support: bool,

    /// Subscribe to all subnets regardless of committee membership.
    pub subscribe_all_subnets: bool,

    /// Target number of connected peers.
    ///
    /// If not specified, the target is calculated dynamically based on active subnets using the
    /// formula: BASE_PEER_COUNT + active_subnets * PEERS_PER_SUBNET, capped at MAX_PEER_COUNT.
    /// If specified, this static value is used regardless of subnet count.
    pub target_peers: Option<usize>,

    /// Attempt to construct external port mappings with UPnP.
    pub upnp_enabled: bool,

    /// When gossip message IDs switch from v1 to the topic-bound v2 form, as a duration since
    /// the UNIX epoch. `None` keeps v1. The client derives it from the SSV Glamsterdam fork
    /// epoch of the network once the genesis time is known.
    pub gossip_message_id_v2_activation: Option<Duration>,
}

impl Config {
    pub fn new(network_dir: NetworkDir) -> Self {
        let listen_addresses = ListenAddress::V4(ListenAddr {
            addr: DEFAULT_IPV4_ADDRESS,
            disc_port: DEFAULT_DISC_PORT,
            quic_port: DEFAULT_QUIC_PORT,
            tcp_port: DEFAULT_TCP_PORT,
        });

        Self {
            network_dir,
            listen_addresses,
            enr_address: (None, None),
            disable_enr_auto_update: false,
            enr_udp4_port: None,
            enr_quic4_port: None,
            enr_tcp4_port: None,
            enr_udp6_port: None,
            enr_tcp6_port: None,
            enr_quic6_port: None,
            target_peers: None,
            boot_nodes_enr: vec![],
            boot_nodes_multiaddr: vec![],
            disable_gossipsub_peer_scoring: false,
            disable_gossipsub_topic_scoring: true,
            disable_discovery: false,
            disable_quic_support: false,
            subscribe_all_subnets: false,
            upnp_enabled: true,
            gossip_message_id_v2_activation: None,
        }
    }
}
