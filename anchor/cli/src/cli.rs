use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::NonZeroU16,
    path::PathBuf,
};

use axum::http::HeaderValue;
use beacon_node_fallback::ApiTopic;
use clap::{
    Parser,
    builder::{ArgAction, ArgPredicate},
};
use global_config::defaults::{
    DEFAULT_EXTERNAL_API, DEFAULT_HTTP_API, DEFAULT_METRICS, DEFAULT_NETWORK,
    DEFAULT_NODE_ENDPOINTS,
};
use logging::FileLoggingFlags;

#[derive(Parser, Clone, Debug)]
#[clap(next_help_heading = "Security Options")]
pub struct SecurityOptions {
    #[clap(
        long,
        global = true,
        value_name = "PATH",
        help = "Path to the operator key file. File name needs to end in \
                `.txt` for unencrypted keys, or `.json` for encrypted keys. \
                If not provided, Anchor will look for the key in the data dir. \
                If provided and the file does not exist, Anchor will exit.",
        display_order = 0
    )]
    pub key_file: Option<PathBuf>,

    #[clap(
        long,
        global = true,
        value_name = "PATH",
        help = "Path to the password used to decrypt the operator private key. \
                If not provided but required, Anchor will request the password interactively.",
        display_order = 0
    )]
    pub password_file: Option<PathBuf>,
}

#[derive(Parser, Clone, Debug)]
#[clap(next_help_heading = "External APIs")]
pub struct ExternalApis {
    #[clap(
        long,
        default_value = DEFAULT_NODE_ENDPOINTS.beacon_node,
        value_name = "NETWORK_ADDRESSES",
        value_delimiter = ',',
        help = "Comma-separated addresses to one or more beacon node HTTP APIs.",

        display_order = 0
    )]
    pub beacon_nodes: Option<Vec<String>>,

    #[clap(
        long,
        value_name = "NETWORK_ADDRESSES",
        default_value = DEFAULT_NODE_ENDPOINTS.execution_node,
        value_delimiter = ',',
        help = "Comma-separated addresses to one or more execution node JSON-RPC APIs.",
        display_order = 0
    )]
    pub execution_rpc: Option<Vec<String>>,

    #[clap(
        long,
        value_name = "NETWORK_ADDRESSES",
        value_delimiter = ',',
        default_value = DEFAULT_NODE_ENDPOINTS.execution_node_ws,
        help = "Address of execution node WS API.",
        display_order = 0
    )]
    pub execution_ws: Option<String>,

    #[clap(
        long,
        value_name = "CERTIFICATE_FILES",
        value_delimiter = ',',
        help = "Comma-separated paths to custom TLS certificates to use when connecting \
                to a beacon node (and/or proposer node). These certificates must be in PEM format and are used \
                in addition to the OS trust store. Commas must only be used as a \
                delimiter, and must not be part of the certificate path.",
        display_order = 0
    )]
    pub beacon_nodes_tls_certs: Option<Vec<PathBuf>>,

    #[clap(
        long,
        value_name = "CERTIFICATE_FILES",
        value_delimiter = ',',
        help = "Comma-separated paths to custom TLS certificates to use when connecting \
                to an execution node. These certificates must be in PEM format and are used \
                in addition to the OS trust store. Commas must only be used as a \
                delimiter, and must not be part of the certificate path",
        display_order = 0
    )]
    pub execution_nodes_tls_certs: Option<Vec<PathBuf>>,

    #[clap(
        long,
        value_name = "API_TOPICS",
        value_delimiter = ',',
        help = "Comma-separated list of beacon API topics to broadcast to all beacon nodes. \
                Default (when flag is omitted) is to broadcast subscriptions only.",
        display_order = 0
    )]
    pub broadcast: Option<Vec<ApiTopic>>,

    #[clap(
        long,
        value_name = "SYNC_TOLERANCES",
        value_delimiter = ',',
        default_value = DEFAULT_EXTERNAL_API.sync_tolerances,
        help = "A comma-separated list of 3 values which sets the size of each sync distance range when \
                determining the health of each connected beacon node. \
                The first value determines the `Synced` range. If a connected beacon node is synced to within \
                this number of slots it is considered 'Synced'. \
                The second value determines the `Small` sync distance range. This range starts immediately after \
                the `Synced` range. \
                The third value determines the `Medium` sync distance range. This range starts immediately after \
                the `Small` range. \
                Any sync distance larger than the `Medium` range is considered `Large`. \
                For example, a value of '8,8,48' would mean: \
                Synced: 0..=8, Small: 9..=16, Medium: 17..=64, Large: 65..",
        display_order = 0
    )]
    pub beacon_nodes_sync_tolerances: Vec<u64>,
}

#[derive(Parser, Clone, Debug)]
#[clap(next_help_heading = "HTTP API Options")]
pub struct HttpApiOptions {
    #[clap(
        long,
        help = "Enable the RESTful HTTP API server. Disabled by default.",
        display_order = 0
    )]
    pub http: bool,

    // Note: The HTTP server is **not** encrypted (i.e., not HTTPS) and therefore it is
    // unsafe to publish on a public network.
    //
    // If the `--http-address` flag is used, the `--unencrypted-http-transport` flag
    // must also be used in order to make it clear to the user that this is unsafe.
    #[clap(
        long,
        value_name = "ADDRESS",
        help = "Set the address for the HTTP address. The HTTP server is not encrypted \
                and therefore it is unsafe to publish on a public network. When this \
                flag is used, it additionally requires the explicit use of the \
                `--unencrypted-http-transport` flag to ensure the user is aware of the \
                risks involved. For access via the Internet, users should apply \
                transport-layer security like a HTTPS reverse-proxy or SSH tunneling.",
        display_order = 0,
        requires = "http",
        requires = "unencrypted_http_transport"
    )]
    pub http_address: Option<IpAddr>,

    #[clap(
        long,
        help = "This is a safety flag to ensure that the user is aware that the http \
                transport is unencrypted and using a custom HTTP address is unsafe.",
        display_order = 0,
        requires = "http_address"
    )]
    pub unencrypted_http_transport: bool,

    #[clap(
        long,
        value_name = "PORT",
        requires = "http",
        help = format!("Set the listen TCP port for the RESTful HTTP API server. Defaults to {} if --http is set.", DEFAULT_HTTP_API.port_str),
        display_order = 0,
        default_value_if("http", ArgPredicate::IsPresent, DEFAULT_HTTP_API.port_str)
    )]
    pub http_port: Option<u16>,

    #[clap(
        long,
        value_name = "ORIGIN",
        help = "Set the value of the Access-Control-Allow-Origin response HTTP header. \
                Use * to allow any origin (not recommended in production). \
                If no value is supplied, the CORS allowed origin is set to the listen \
                address of this server (e.g., http://localhost:5062).",
        display_order = 0,
        requires = "http"
    )]
    pub http_allow_origin: Option<HeaderValue>,
}

#[derive(Parser, Clone, Debug)]
#[clap(next_help_heading = "Metrics Options")]
pub struct MetricsOptions {
    #[clap(
        long,
        help = "Enable the Prometheus metrics HTTP server. Disabled by default.",
        display_order = 0
    )]
    pub metrics: bool,

    #[clap(
        long,
        value_name = "ADDRESS",
        help = format!("Set the listen address for the Prometheus metrics HTTP server. Defaults to {} if --metrics is set.", DEFAULT_METRICS.host),
        default_value_if("metrics", ArgPredicate::IsPresent, DEFAULT_METRICS.host),
        display_order = 0,
        requires = "metrics"
    )]
    pub metrics_address: Option<IpAddr>,

    #[clap(
        long,
        value_name = "PORT",
        help = format!("Set the listen TCP port for the Prometheus metrics HTTP server. Defaults to {} if --metrics is set.", DEFAULT_METRICS.port_str),
        display_order = 0,
        default_value_if("metrics", ArgPredicate::IsPresent, DEFAULT_METRICS.port_str),
        requires = "metrics"
    )]
    pub metrics_port: Option<u16>,

    #[clap(
        long,
        help = "Enable per validator metrics for > 64 validators. \
                Note: This flag is automatically enabled for < 65 validators. \
                Enabling this metric for higher validator counts will lead to higher volume \
                of prometheus metrics being collected.",
        display_order = 0
    )]
    pub enable_high_validator_count_metrics: bool,

    #[clap(
        long,
        value_name = "ORIGIN",
        help = "Set the value of the Access-Control-Allow-Origin response HTTP header \
                for the metrics server. Use * to allow any origin (not recommended in production). \
                If no value is supplied, the CORS allowed origin is set to the listen \
                address of this server (e.g., http://localhost:5164).",
        display_order = 0,
        requires = "metrics"
    )]
    pub metrics_allow_origin: Option<HeaderValue>,
}

#[derive(Parser, Clone, Debug)]
#[clap(next_help_heading = "Network Options")]
pub struct NetworkOptions {
    #[clap(
        long,
        value_name = "ADDRESS",
        value_delimiter = ',',
        help = "The address anchor will listen for UDP and TCP connections. To listen \
                      over IpV4 and IpV6 set this flag twice with the different values.\n\
                      Examples:\n\
                      - --listen-addresses '0.0.0.0' will listen over IPv4.\n\
                      - --listen-addresses '::' will listen over IPv6.\n\
                      - --listen-addresses '0.0.0.0' --listen-addresses '::' will listen over both \
                      IPv4 and IPv6. The order of the given addresses is not relevant. However, \
                      multiple IPv4, or multiple IPv6 addresses will not be accepted.",
        num_args(0..=2),
        action = ArgAction::Append,
        default_value = DEFAULT_NETWORK.address,
    )]
    pub listen_addresses: Vec<IpAddr>,

    #[clap(
        long,
        value_name = "PORT",
        help = "The TCP/UDP ports to listen on. There are two UDP ports. \
                      The discovery UDP and TCP port will be set to this value. The Quic UDP port will be set to this value + 1. The discovery port can be modified by the \
                      --discovery-port flag and the quic port can be modified by the --quic-port flag. If listening over both IPv4 and IPv6 the --port flag \
                      will apply to the IPv4 address and --port6 to the IPv6 address. If this flag is not set, the default values will be 12001 for discovery and 13001 for TCP.",
        action = ArgAction::Set,
    )]
    pub port: Option<u16>,

    #[clap(
        long,
        value_name = "PORT",
        help = "The TCP/UDP ports to listen on over IPv6 when listening over both IPv4 and \
                      IPv6. The Quic UDP port will be set to this value + 1.",
        action = ArgAction::Set,
    )]
    pub port6: Option<u16>,

    #[clap(
        long,
        value_name = "PORT",
        help = "The UDP port that discovery will listen on. Defaults to --port if --port is explicitly specified, and `12001` otherwise.",
        action = ArgAction::Set,
    )]
    pub discovery_port: Option<u16>,

    #[clap(
        long,
        value_name = "PORT",
        help = "The UDP port that discovery will listen on over IPv6 if listening over \
                      both IPv4 and IPv6. Defaults to `discovery_port`",
        action = ArgAction::Set,
    )]
    pub discovery_port6: Option<u16>,

    #[clap(
        long,
        value_name = "PORT",
        help = "The UDP port that quic will listen on. Defaults to `port` + 1",
        action = ArgAction::Set,
    )]
    pub quic_port: Option<u16>,

    #[clap(
        long,
        value_name = "PORT",
        help = "The UDP port that quic will listen on over IPv6 if listening over \
                      both IPv4 and IPv6. Defaults to `port6` + 1",
        action = ArgAction::Set,
    )]
    pub quic_port6: Option<u16>,

    #[clap(
        long,
        help = "Sets all listening TCP/UDP ports to 0, allowing the OS to choose some \
                       arbitrary free ports.",
        action = ArgAction::SetTrue,
        hide = true,
    )]
    pub use_zero_ports: bool,

    #[clap(
        long,
        help = "Disables UPnP support. Setting this will prevent Anchor \
            from attempting to automatically establish external port mappings.",
        default_value = "false"
    )]
    pub disable_upnp: bool,

    #[clap(
        long,
        help = "Specify the target number of connected peers. If omitted, the target is calculated \
                dynamically based on active subnets (60 base + 3 per subnet, capped at 150)",
        action = ArgAction::Set,
    )]
    pub target_peers: Option<usize>,

    #[clap(
        long,
        global = true,
        value_delimiter = ',',
        help = "One or more comma-delimited ENRs or Multiaddrs to bootstrap the p2p network",
        display_order = 0
    )]
    pub boot_nodes: Vec<String>,

    #[clap(
        long,
        value_name = "ADDRESS",
        global = true,
        help = "The IPv4 address to broadcast to other peers on how to reach \
                      this node. Set this only if you are sure other nodes can connect to your \
                      local node on this address. This will update the `ip4` ENR field accordingly.",
        display_order = 0
    )]
    pub enr_address: Option<Ipv4Addr>,

    #[clap(
        long,
        value_name = "ADDRESS",
        global = true,
        help = "The IPv6 address to broadcast to other peers on how to reach \
                      this node. Set this only if you are sure other nodes can connect to your \
                      local node on this address. This will update the `ip6` ENR field accordingly.",
        display_order = 0
    )]
    pub enr_address6: Option<Ipv6Addr>,

    #[clap(
        long,
        value_name = "PORT",
        global = true,
        help = "The UDP4 port of the local ENR. Set this only if you are sure other nodes \
                      can connect to your local node on this port over IPv4.",
        display_order = 0
    )]
    pub enr_udp_port: Option<NonZeroU16>,

    #[clap(
        long,
        value_name = "PORT",
        global = true,
        help = "The TCP4 port of the local ENR. Set this only if you are sure other nodes \
                      can connect to your local node on this port over IPv4. The --port flag is \
                      used if this is not set.",
        display_order = 0
    )]
    pub enr_tcp_port: Option<NonZeroU16>,

    #[clap(
        long,
        value_name = "PORT",
        global = true,
        help = "The quic UDP4 port that will be set on the local ENR. Set this only if you are sure other nodes \
                      can connect to your local node on this port over IPv4.",
        display_order = 0
    )]
    pub enr_quic_port: Option<NonZeroU16>,

    #[clap(
        long,
        value_name = "PORT",
        global = true,
        help = "The UDP6 port of the local ENR. Set this only if you are sure other nodes \
                      can connect to your local node on this port over IPv6.",
        display_order = 0
    )]
    pub enr_udp6_port: Option<NonZeroU16>,

    #[clap(
        long,
        value_name = "PORT",
        global = true,
        help = "The TCP6 port of the local ENR. Set this only if you are sure other nodes \
                      can connect to your local node on this port over IPv6. The --port6 flag is \
                      used if this is not set.",
        display_order = 0
    )]
    pub enr_tcp6_port: Option<NonZeroU16>,

    #[clap(
        long,
        value_name = "PORT",
        global = true,
        help = "The quic UDP6 port that will be set on the local ENR. Set this only if you are sure other nodes \
                      can connect to your local node on this port over IPv6.",
        display_order = 0
    )]
    pub enr_quic6_port: Option<NonZeroU16>,

    #[clap(
        long,
        global = true,
        help = "Discovery can automatically discover external addresses if the node has correctly set up port forwards. \
                It will automatically update this nodes ENR with values it finds. This can have undesired effects for complicated networks. \
                Setting this flag will disable discovery from updating the ENR from CLI set values.",
        display_order = 0
    )]
    pub disable_enr_auto_update: bool,

    #[clap(
        long,
        help = "Subscribe to all subnets, regardless of committee membership.",
        display_order = 0
    )]
    pub subscribe_all_subnets: bool,

    #[clap(long, help = "Disables gossipsub peer scoring.", display_order = 0)]
    pub disable_gossipsub_peer_scoring: bool,

    #[clap(long, help = "Disables gossipsub topic scoring.", hide = true)]
    pub disable_gossipsub_topic_scoring: bool,
}

#[derive(Parser, Clone, Debug)]
#[clap(next_help_heading = "Payload Building Options")]
pub struct PayloadBuildingOptions {
    #[clap(
        long,
        value_name = "INTEGER",
        help = "Target gas limit of validator registrations for all validators managed by this \
                operator, 36000000 if omitted or zero. Registrations stop at the Gloas (ePBS) fork; \
                from then on this flag has no effect and --gas-limit-epbs applies, with no \
                fallback between them.",
        display_order = 0
    )]
    pub gas_limit: Option<u64>,

    #[clap(
        long,
        value_name = "INTEGER",
        help = "Counterpart of --gas-limit applied from the Gloas (ePBS) fork onward: target \
                gas limit of proposer preferences. Omission or zero uses the SSV network's \
                schedule for the proposal epoch, with 36000000 as the fallback. An explicit \
                positive value overrides the schedule and must match the committee's target \
                for threshold signing.",
        display_order = 0
    )]
    pub gas_limit_epbs: Option<u64>,

    #[clap(
        long,
        alias = "private-tx-proposals",
        help = "Deprecated and ignored. Validator registrations are now always created.",
        display_order = 0,
        hide = true
    )]
    pub builder_proposals: bool,

    #[clap(
        long,
        value_name = "UINT64",
        help = "Defines the boost factor, \
                a percentage multiplier to apply to the builder's payload value \
                when choosing between a builder payload header and payload from \
                the local execution node.",
        conflicts_with = "prefer_builder_proposals",
        display_order = 0
    )]
    pub builder_boost_factor: Option<u64>,

    #[clap(
        long,
        help = "If this flag is set, Anchor will always prefer blocks \
                constructed by builders, regardless of payload value.",
        display_order = 0
    )]
    pub prefer_builder_proposals: bool,

    #[clap(
        long,
        value_name = "MILLISECONDS",
        default_value_t = 0,
        help = "Wait until this many milliseconds into the slot before requesting a block for a \
                proposer duty, giving builders longer to bid for it. This is a minimum offset from \
                the start of the slot, not extra latency: if the RANDAO pre-consensus round \
                already finished later than this, no additional wait happens. A recommended \
                starting value is 300. Higher values increase the risk of missing the block \
                proposal. Applies to slots before the Gloas (ePBS) fork; from that fork on, \
                --proposer-delay-epbs-ms applies instead.",
        display_order = 0
    )]
    pub proposer_delay_ms: u64,

    #[clap(
        long,
        value_name = "MILLISECONDS",
        default_value_t = 0,
        help = "Counterpart of --proposer-delay-ms applied from the Gloas (ePBS) fork onward: \
                each proposer duty uses whichever value matches the fork at its slot, with no \
                fallback between them. Post-ePBS slots leave less headroom after the block \
                request, so this value has a hard 1000ms cap that \
                --allow-dangerous-proposer-delay does not raise.",
        display_order = 0
    )]
    pub proposer_delay_epbs_ms: u64,

    #[clap(
        long,
        help = "Permit a --proposer-delay-ms above the safety threshold. Delays this large \
                significantly increase the risk of missed block proposals. Only set this if you \
                understand the trade-off. Does not apply to --proposer-delay-epbs-ms, which has \
                a hard cap instead.",
        display_order = 0
    )]
    pub allow_dangerous_proposer_delay: bool,
}

#[derive(Parser, Clone, Debug)]
#[clap(name = "node", about = "Start Anchor node")]
pub struct Node {
    /// Override the network configuration for the SSV Glamsterdam fork epoch.
    #[arg(long, value_name = "EPOCH")]
    pub glamsterdam_epoch: Option<u64>,

    #[clap(flatten)]
    pub security_options: SecurityOptions,

    #[clap(flatten)]
    pub external_apis: ExternalApis,

    #[clap(flatten)]
    pub http_api_options: HttpApiOptions,

    #[clap(flatten)]
    pub metrics_options: MetricsOptions,

    #[clap(flatten)]
    pub network_options: NetworkOptions,

    #[clap(flatten)]
    pub payload_building_options: PayloadBuildingOptions,

    #[clap(
        long,
        help = "Disable the latency measurement service.",
        display_order = 0
    )]
    pub disable_latency_measurement_service: bool,

    #[clap(
        long,
        help = "Disable the beacon head monitor which tries to attest as soon as any of the \
                configured beacon nodes sends a head event. Leaving the service enabled is \
                recommended, but disabling it can lead to reduced bandwidth and more predictable \
                usage of the primary beacon node (rather than the fastest BN)."
    )]
    pub disable_beacon_head_monitor: bool,

    #[clap(
        long,
        help = "Disable the payload available monitor. This monitor listens for notifications from \
                beacon nodes that a slot's execution payload envelope was imported and, for a \
                payload attestation (PTC) duty, checks that beacon node early: it signs as soon as \
                the node reports the payload present and blob data available. Otherwise signing \
                falls back to the payload attestation deadline (75% of the slot). This monitor is \
                enabled by default and has no effect before the Gloas fork."
    )]
    pub disable_payload_available_monitor: bool,

    #[clap(
        long,
        help = "Disable slashing protection for all validator clients. DO NOT ENABLE THIS UNLESS YOU HAVE A MORE THAN SUFFICIENT REASON TO",
        hide = true,
        display_order = 0
    )]
    pub disable_slashing_protection: bool,

    // debugging stuff
    #[clap(
        long,
        hide = true,
        help = "Act as if we were a certain operator, except for sending messages."
    )]
    pub impostor: Option<u64>,

    // Performance options
    #[clap(
        long,
        help = "The number of maximum concurrent workers. Defaults to logical cores.",
        hide = true,
        display_order = 0
    )]
    pub max_workers: Option<usize>,

    #[clap(
        long,
        value_delimiter = ',',
        help = "Override size for a specific queue. Needs to be of the format \"queue_name=42\".",
        hide = true,
        display_order = 0
    )]
    pub work_queue_size: Vec<String>,

    // Operator Doppelgänger Protection
    #[clap(
        long,
        help = "Enable operator doppelgänger protection. When enabled, the node blocks all \
                outgoing messages and monitors the network for messages signed with its operator ID \
                that reference slots after startup. Shuts down if a twin operator is detected \
                to prevent QBFT protocol violations.",
        display_order = 0,
        default_value_t = false,
        action = ArgAction::Set
    )]
    pub operator_dg: bool,

    #[clap(
        long,
        value_name = "EPOCHS",
        help = "Number of epochs to monitor for twin operators using slot-based detection. \
                During monitoring, outgoing messages remain blocked and the node checks incoming \
                messages for slots after startup to detect duplicate operator instances.",
        display_order = 0,
        default_value_t = 2,
        requires = "operator_dg"
    )]
    pub operator_dg_wait_epochs: u64,

    // Majority fork protection
    #[clap(
        long,
        help = "Enable strict majority fork protection. When enabled, the node will not \
                participate in attestation production if the checkpoint roots mismatch. \
                Using this flag might reduce validator performance if cluster operators have \
                struggling nodes, but can help to avoid finalization of a faulty majority fork.",
        display_order = 0
    )]
    pub strict_mfp: bool,

    #[clap(
        long,
        help = "Restore the pre-SIP-102 2s proposer QBFT round timeout instead of the SIP-102 \
                1.5s one. This is a committee-wide protocol parameter, not a local performance \
                knob: configure it identically across all operators of every shared committee. \
                A rollback only takes effect once at most f operators of a committee still run \
                the SIP-102 timeout.",
        display_order = 0
    )]
    pub legacy_proposer_round_timeout: bool,

    #[clap(
        long,
        help = "Enable parallel querying and scoring of attestation data across multiple beacon \
                nodes. When enabled, Anchor queries all configured beacon nodes simultaneously \
                and selects the attestation data with the highest score based on checkpoint \
                epochs and head block proximity. Only useful with multiple beacon nodes. \
                Note: WAD is bypassed when the beacon head monitor (enabled by default, see \
                --disable-beacon-head-monitor) wins the eager-attest race for a slot; the \
                firing BN is queried directly. WAD still runs on the fallback path.",
        display_order = 0
    )]
    pub with_weighted_attestation_data: bool,

    #[clap(flatten)]
    pub logging_flags: FileLoggingFlags,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gas_limit_distinguishes_omission_from_explicit_values() {
        for (args, expected) in [
            (vec!["anchor"], None),
            (vec!["anchor", "--gas-limit", "36000000"], Some(36_000_000)),
            (vec!["anchor", "--gas-limit", "0"], Some(0)),
        ] {
            let options = PayloadBuildingOptions::try_parse_from(args).unwrap();
            assert_eq!(options.gas_limit, expected);
            assert_eq!(options.gas_limit_epbs, None);
        }
    }

    #[test]
    fn gas_limit_epbs_distinguishes_omission_from_explicit_values() {
        for (args, expected) in [
            (vec!["anchor"], None),
            (
                vec!["anchor", "--gas-limit-epbs", "36000000"],
                Some(36_000_000),
            ),
            (vec!["anchor", "--gas-limit-epbs", "0"], Some(0)),
        ] {
            let options = PayloadBuildingOptions::try_parse_from(args).unwrap();
            assert_eq!(options.gas_limit_epbs, expected);
            assert_eq!(options.gas_limit, None);
        }
    }
}
