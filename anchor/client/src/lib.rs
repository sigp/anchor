mod builder_definitions;
pub mod config;
mod key;
mod metrics;
mod notifier;

use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    net::SocketAddr,
    num::NonZeroU64,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anchor_validator_store::{
    AnchorValidatorStore, metadata_service::MetadataService,
    registration_service::RegistrationService,
};
use beacon_node_fallback::{
    BeaconNodeFallback, CandidateBeaconNode,
    beacon_head_monitor::{HeadEvent, PayloadAvailableEvent},
    start_fallback_updater_service,
};
use bls::PublicKeyBytes;
use config::Config;
use database::{NetworkDatabase, OwnOperatorId};
use duties_tracker::{duties_tracker::DutiesTracker, voluntary_exit_tracker::VoluntaryExitTracker};
use eth::{
    index_sync::start_validator_index_syncer, voluntary_exit_processor::start_exit_processor,
};
use eth2::{BeaconNodeHttpClient, Timeouts, types::ProposerData};
use message_receiver::NetworkMessageReceiver;
use message_sender::{MessageSender, NetworkMessageSender, impostor::ImpostorMessageSender};
use message_validator::Validator;
use network::Network;
use openssl::rsa::Rsa;
use operator_doppelganger::OperatorDoppelgangerService;
use parking_lot::RwLock;
use qbft_manager::QbftManager;
use reqwest::{Certificate, ClientBuilder};
use sensitive_url::SensitiveUrl;
use signature_collector::SignatureCollectorManager;
use slashing_protection::SlashingDatabase;
use slot_clock::{SlotClock, SystemTimeSlotClock};
use subnet_service::start_subnet_service;
use task_executor::TaskExecutor;
use tokio::{
    net::TcpListener,
    select,
    sync::{
        Mutex, broadcast,
        mpsc::{self, unbounded_channel},
    },
    time::{Instant, interval, sleep},
};
use tracing::{debug, error, info, warn};
use types::{Epoch, EthSpec, GasLimitSchedule, GasLimitScheduleEntry, Hash256, Slot};
use validator_metrics::set_gauge;
use validator_services::{
    attestation_service::AttestationServiceBuilder,
    block_service::BlockServiceBuilder,
    builder_preferences_service::BuilderPreferencesService,
    duties_service,
    duties_service::{DutiesServiceBuilder, SelectionProofConfig},
    latency_service::start_latency_service,
    payload_attestation_service::PayloadAttestationService,
    preparation_service::PreparationServiceBuilder,
    proposer_preferences_service::ProposerPreferencesService,
    request_auth_cache::RequestAuthCache,
    sync_committee_service::SyncCommitteeService,
};

use crate::{key::read_or_generate_private_key, notifier::spawn_notifier};

/// Specific timeout constants for HTTP requests involved in different validator duties.
/// This can help ensure that proper endpoint fallback occurs.
const HTTP_ATTESTATION_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_ATTESTER_DUTIES_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_ATTESTATION_SUBSCRIPTIONS_TIMEOUT_QUOTIENT: u32 = 24;
const HTTP_LIVENESS_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_PROPOSAL_TIMEOUT_QUOTIENT: u32 = 2;
const HTTP_PROPOSER_DUTIES_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_SYNC_COMMITTEE_CONTRIBUTION_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_SYNC_DUTIES_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_PTC_DUTIES_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_INCLUSION_LIST_DUTIES_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_PAYLOAD_ATTESTATION_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_GET_BEACON_BLOCK_SSZ_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_GET_DEBUG_BEACON_STATE_QUOTIENT: u32 = 4;
const HTTP_GET_DEPOSIT_SNAPSHOT_QUOTIENT: u32 = 4;
const HTTP_GET_VALIDATOR_BLOCK_TIMEOUT_QUOTIENT: u32 = 4;
const HTTP_DEFAULT_TIMEOUT_QUOTIENT: u32 = 4;
// Mirrors Lighthouse's `MAX_HEAD_EVENT_QUEUE_LEN` in `validator_client/src/lib.rs`.
const MAX_HEAD_EVENT_QUEUE_LEN: usize = 1_024;

// Mirrors Lighthouse's `MAX_PAYLOAD_AVAILABLE_EVENT_QUEUE_LEN` in `validator_client/src/lib.rs`.
const MAX_PAYLOAD_AVAILABLE_EVENT_QUEUE_LEN: usize = 1_024;

pub struct Client {}

/// The schedule entry a nonzero `--gas-limit-epbs` differs from: the one in force at `epoch`,
/// otherwise the earliest upcoming one. Zero is not an override.
fn differing_schedule_entry(
    configured_gas_limit: u64,
    schedule: &GasLimitSchedule,
    epoch: Epoch,
) -> Option<&GasLimitScheduleEntry> {
    if configured_gas_limit == 0 {
        return None;
    }
    schedule
        .entry_for_epoch(epoch)
        .filter(|entry| configured_gas_limit != entry.gas_limit)
        .or_else(|| {
            // Entries are stored latest first, so the reverse walk finds the earliest.
            schedule
                .as_vec()
                .iter()
                .rev()
                .find(|entry| entry.epoch > epoch && configured_gas_limit != entry.gas_limit)
        })
}

fn warn_gas_limit_differs_from_schedule(
    configured_gas_limit: u64,
    schedule: &GasLimitSchedule,
    epoch: Epoch,
) {
    if let Some(entry) = differing_schedule_entry(configured_gas_limit, schedule, epoch) {
        warn!(
            configured_gas_limit,
            scheduled_gas_limit = entry.gas_limit,
            activation_epoch = %entry.epoch,
            "--gas-limit-epbs differs from the SSV schedule; honoring the override. Proposer \
             preferences are published only if enough operators in the committee sign the \
             same value"
        );
    }
}

/// Whether `--gas-limit` is set on a node that starts at or past the Gloas fork, where it no
/// longer applies: registrations stop at the fork and proposer preferences read
/// `--gas-limit-epbs`.
fn pre_gloas_gas_limit_ignored(
    configured_gas_limit: Option<u64>,
    current_epoch: Epoch,
    gloas_epoch: Epoch,
) -> bool {
    configured_gas_limit.is_some_and(|limit| limit != 0) && current_epoch >= gloas_epoch
}

fn local_proposer_assignment_at_slot(
    proposers: &HashMap<Epoch, (Hash256, Vec<ProposerData>)>,
    slots_per_epoch: u64,
    slot: Slot,
    validator_pubkey: &PublicKeyBytes,
) -> bool {
    proposers
        .get(&slot.epoch(slots_per_epoch))
        .is_some_and(|(_, duties)| {
            duties
                .iter()
                .any(|duty| duty.slot == slot && duty.pubkey == *validator_pubkey)
        })
}

impl Client {
    /// Runs the Anchor Client
    pub async fn run<E: EthSpec>(executor: TaskExecutor, mut config: Config) -> Result<(), String> {
        // Attempt to raise soft fd limit. The behavior is OS specific:
        // `linux` - raise soft fd limit to hard
        // `macos` - raise soft fd limit to `min(kernel limit, hard fd limit)`
        // `windows` & rest - noop
        match fdlimit::raise_fd_limit().map_err(|e| format!("Unable to raise fd limit: {e}"))? {
            fdlimit::Outcome::LimitRaised { from, to } => {
                debug!(
                    old_limit = from,
                    new_limit = to,
                    "Raised soft open file descriptor resource limit"
                );
            }
            fdlimit::Outcome::Unsupported => {
                debug!("Raising soft open file descriptor resource limit is not supported");
            }
        };

        info!(
            beacon_nodes = ?config.beacon_nodes,
            execution_nodes = ?config.execution_nodes,
            execution_nodes_websocket = ?config.execution_nodes_websocket,
            data_dir = %config.global_config.data_dir,
            version = version::VERSION,
            "Starting the Anchor client"
        );

        let spec = Arc::new(
            config
                .global_config
                .ssv_network
                .eth2_network
                .chain_spec::<E>()?,
        );

        // Create shared fork schedule for fork-aware components
        let fork_schedule = Arc::new(config.global_config.ssv_network.fork_schedule.clone());
        let gas_limit_schedule = &config.global_config.ssv_network.gas_limit_schedule;

        let key = read_or_generate_private_key(
            &config.global_config.data_dir,
            config.key_file.as_deref(),
            config.password_file.as_deref(),
        )?;
        let err = |e| format!("Unable to derive public key: {e:?}");
        let pubkey = Rsa::from_public_components(
            key.n().to_owned().map_err(err)?,
            key.e().to_owned().map_err(err)?,
        )
        .map_err(err)?;

        // Load the builder definitions before spawning any service so an invalid file fails
        // startup immediately rather than after the sync and doppelganger waits below. The
        // store and the `RequestAuthCache` are required by `BlockServiceBuilder::build()` and
        // are shared with the builder-preferences service, the cache's only `prune()` caller.
        // Lighthouse validates most beacon-API bounds. The SSV constraints from SIP-94
        // section 5 and the `builder_pubkeys` bound its load validation misses are enforced in
        // `builder_definitions`.
        let configured_builders = builder_definitions::open_and_validate(
            &config.global_config.data_dir.builder_definitions_dir(),
        )
        .map_err(|e| format!("Failed to load builder definitions: {e}"))?;

        // Start the processor
        let processor_senders = processor::spawn(config.processor, executor.clone());

        // Optionally start the metrics server.
        let http_metrics_shared_state = if config.http_metrics.enabled {
            let shared_state = Arc::new(RwLock::new(http_metrics::Shared {
                genesis_time: None,
                duties_service: None,
                network_registry: None,
            }));

            let exit = executor.exit();

            // Attempt to bind to the socket
            let socket = SocketAddr::new(
                config.http_metrics.listen_addr,
                config.http_metrics.listen_port,
            );
            let listener = TcpListener::bind(socket)
                .await
                .map_err(|e| format!("Unable to bind to metrics server port: {e}"))?;

            let metrics_future = http_metrics::serve(
                listener,
                shared_state.clone(),
                config.http_metrics.allow_origin(),
                exit,
            );

            executor.spawn_without_exit(metrics_future, "metrics-http");

            metrics::expose_anchor_version();
            metrics::expose_process_start_time();

            Some(shared_state)
        } else {
            info!("HTTP metrics server is disabled");
            None
        };

        // Optionally run the http_api server
        let http_api_shared_state = Arc::new(RwLock::new(http_api::Shared {
            database_state: None,
        }));
        let state = http_api_shared_state.clone();

        executor.spawn(
            async {
                if let Err(error) = http_api::run(config.http_api, state).await {
                    error!(error, "Failed to run HTTP API");
                }
            },
            "http_api_server",
        );

        // Initialize slashing protection.
        let slashing_db_path = config.global_config.data_dir.slashing_database_file();
        let slashing_protection = Arc::new(
            SlashingDatabase::open_or_create(&slashing_db_path).map_err(|e| {
                format!("Failed to open or create slashing protection database: {e:?}",)
            })?,
        );

        let last_beacon_node_index = config
            .beacon_nodes
            .len()
            .checked_sub(1)
            .ok_or_else(|| "No beacon nodes defined.".to_string())?;

        let beacon_node_setup = |x: (usize, &SensitiveUrl)| {
            let i = x.0;
            let url = x.1;
            let slot_duration = spec.get_slot_duration();

            let mut beacon_node_http_client_builder = ClientBuilder::new();

            // Add new custom root certificates if specified.
            if let Some(certificates) = &config.beacon_nodes_tls_certs {
                for cert in certificates {
                    beacon_node_http_client_builder = beacon_node_http_client_builder
                        .add_root_certificate(load_pem_certificate(cert)?);
                }
            }

            let beacon_node_http_client = beacon_node_http_client_builder
                // Set default timeout to be the full slot duration.
                .timeout(slot_duration)
                .build()
                .map_err(|e| format!("Unable to build HTTP client: {e:?}"))?;

            // Use quicker timeouts if a fallback beacon node exists.
            let timeouts = if i < last_beacon_node_index && !config.use_long_timeouts {
                info!("Fallback endpoints are available, using optimized timeouts.");
                Timeouts {
                    attestation: slot_duration / HTTP_ATTESTATION_TIMEOUT_QUOTIENT,
                    attester_duties: slot_duration / HTTP_ATTESTER_DUTIES_TIMEOUT_QUOTIENT,
                    attestation_subscriptions: slot_duration
                        / HTTP_ATTESTATION_SUBSCRIPTIONS_TIMEOUT_QUOTIENT,
                    attestation_aggregators: slot_duration / HTTP_ATTESTATION_TIMEOUT_QUOTIENT,
                    liveness: slot_duration / HTTP_LIVENESS_TIMEOUT_QUOTIENT,
                    proposal: slot_duration / HTTP_PROPOSAL_TIMEOUT_QUOTIENT,
                    proposer_duties: slot_duration / HTTP_PROPOSER_DUTIES_TIMEOUT_QUOTIENT,
                    sync_committee_contribution: slot_duration
                        / HTTP_SYNC_COMMITTEE_CONTRIBUTION_TIMEOUT_QUOTIENT,
                    sync_duties: slot_duration / HTTP_SYNC_DUTIES_TIMEOUT_QUOTIENT,
                    sync_aggregators: slot_duration / HTTP_SYNC_DUTIES_TIMEOUT_QUOTIENT,
                    ptc_duties: slot_duration / HTTP_PTC_DUTIES_TIMEOUT_QUOTIENT,
                    inclusion_list_duties: slot_duration
                        / HTTP_INCLUSION_LIST_DUTIES_TIMEOUT_QUOTIENT,
                    payload_attestation: slot_duration / HTTP_PAYLOAD_ATTESTATION_TIMEOUT_QUOTIENT,
                    get_beacon_blocks_ssz: slot_duration
                        / HTTP_GET_BEACON_BLOCK_SSZ_TIMEOUT_QUOTIENT,
                    get_debug_beacon_states: slot_duration / HTTP_GET_DEBUG_BEACON_STATE_QUOTIENT,
                    get_deposit_snapshot: slot_duration / HTTP_GET_DEPOSIT_SNAPSHOT_QUOTIENT,
                    get_validator_block: slot_duration / HTTP_GET_VALIDATOR_BLOCK_TIMEOUT_QUOTIENT,
                    default: slot_duration / HTTP_DEFAULT_TIMEOUT_QUOTIENT,
                }
            } else {
                Timeouts::set_all(slot_duration)
            };

            Ok(BeaconNodeHttpClient::from_components(
                url.clone(),
                beacon_node_http_client,
                timeouts,
            ))
        };

        let beacon_nodes: Vec<BeaconNodeHttpClient> = config
            .beacon_nodes
            .iter()
            .enumerate()
            .map(beacon_node_setup)
            .collect::<Result<Vec<BeaconNodeHttpClient>, String>>()?;

        let proposer_nodes: Vec<BeaconNodeHttpClient> = config
            .proposer_nodes
            .iter()
            .enumerate()
            .map(beacon_node_setup)
            .collect::<Result<Vec<BeaconNodeHttpClient>, String>>()?;

        let num_nodes = beacon_nodes.len();
        // User order of `beacon_nodes` is preserved, so `index` corresponds to the position of
        // the node in `--beacon_nodes`.
        let candidates = beacon_nodes
            .into_iter()
            .enumerate()
            .map(|(index, node)| CandidateBeaconNode::new(node, index))
            .collect();

        // User order of `proposer_nodes` is preserved, so `index` corresponds to the position of
        // the node in `--proposer_nodes`.
        let proposer_candidates = proposer_nodes
            .into_iter()
            .enumerate()
            .map(|(index, node)| CandidateBeaconNode::new(node, index))
            .collect();

        // Set the count for beacon node fallbacks excluding the primary beacon node.
        set_gauge(
            &validator_metrics::ETH2_FALLBACK_CONFIGURED,
            num_nodes.saturating_sub(1) as i64,
        );
        // Set the total beacon node count.
        set_gauge(
            &validator_metrics::TOTAL_BEACON_NODES_COUNT,
            num_nodes as i64,
        );

        // Initialize the number of connected, synced beacon nodes to 0.
        set_gauge(&validator_metrics::ETH2_FALLBACK_CONNECTED, 0);
        set_gauge(&validator_metrics::SYNCED_BEACON_NODES_COUNT, 0);
        // Initialize the number of connected, available beacon nodes to 0.
        set_gauge(&validator_metrics::AVAILABLE_BEACON_NODES_COUNT, 0);

        let mut beacon_nodes: BeaconNodeFallback<_> = BeaconNodeFallback::new(
            candidates,
            config.beacon_node_fallback,
            config.broadcast_topics.clone(),
            spec.clone(),
        );

        let mut proposer_nodes: BeaconNodeFallback<_> = BeaconNodeFallback::new(
            proposer_candidates,
            config.beacon_node_fallback,
            config.broadcast_topics.clone(),
            spec.clone(),
        );

        // Perform some potentially long-running initialization tasks.
        let (genesis_time, genesis_validators_root) = tokio::select! {
            tuple = init_from_beacon_node::<E>(&beacon_nodes, &proposer_nodes) => tuple?,
            () = executor.exit() => return Err("Shutting down".to_string())
        };

        let slot_clock = SystemTimeSlotClock::new(
            spec.genesis_slot,
            Duration::from_secs(genesis_time),
            spec.get_slot_duration(),
        );
        let glamsterdam_epoch = config.global_config.ssv_network.glamsterdam_epoch;
        config.network.gossip_message_id_v2_activation =
            gossip_message_id_v2_activation::<E>(glamsterdam_epoch, &slot_clock)?;
        match glamsterdam_epoch.zip(config.network.gossip_message_id_v2_activation) {
            Some((glamsterdam_epoch, activation)) => info!(
                glamsterdam_epoch,
                activation_unix_seconds = activation.as_secs(),
                "Gossip message ID v2 activates at the SSV Glamsterdam fork epoch"
            ),
            None => info!("SSV Glamsterdam fork epoch not set, gossip message ID stays v1"),
        }

        beacon_nodes.set_slot_clock(slot_clock.clone());
        proposer_nodes.set_slot_clock(slot_clock.clone());

        // Only the beacon_nodes are used for attestation duties, so proposer_nodes do not need a
        // head_send ref.
        if config.enable_beacon_head_monitor {
            let (head_monitor_tx, _) = broadcast::channel::<HeadEvent>(MAX_HEAD_EVENT_QUEUE_LEN);
            beacon_nodes.set_head_send(head_monitor_tx);
        }

        // Subscribe before the head monitor starts so that no events are sent while the
        // channel has no receivers.
        let attestation_head_monitor_rx = beacon_nodes.subscribe_to_head_events();
        let sync_head_monitor_rx = beacon_nodes.subscribe_to_head_events();
        let metadata_head_monitor_rx = beacon_nodes.subscribe_to_head_events();

        // Gate on the same predicate as the payload attestation service below: LH starts the
        // monitor whenever a Gloas epoch is set, including `FAR_FUTURE`, where the service (and so
        // this receiver) would never run.
        let payload_available_rx =
            (config.enable_payload_available_monitor && spec.is_gloas_scheduled()).then(|| {
                let (payload_available_tx, payload_available_rx) =
                    mpsc::channel::<PayloadAvailableEvent>(MAX_PAYLOAD_AVAILABLE_EVENT_QUEUE_LEN);
                beacon_nodes.set_payload_available_send(Arc::new(payload_available_tx));
                Mutex::new(payload_available_rx)
            });

        let beacon_nodes = Arc::new(beacon_nodes);
        start_fallback_updater_service::<_, E>(executor.clone(), beacon_nodes.clone())?;

        let proposer_nodes = Arc::new(proposer_nodes);
        start_fallback_updater_service::<_, E>(executor.clone(), proposer_nodes.clone())?;

        // Wait until genesis has occurred.
        wait_for_genesis(genesis_time).await?;

        // Get network name for database isolation (stable across forks)
        let network_name = config.global_config.ssv_network.network_name.as_str();

        let registry_db_path = config
            .global_config
            .data_dir
            .registry_database_file(&config.global_config.ssv_network)?;
        let database = Arc::new(
            if let Some(impostor) = &config.impostor {
                NetworkDatabase::new_as_impostor(&registry_db_path, impostor, network_name)
            } else {
                NetworkDatabase::new(&registry_db_path, &pubkey, network_name)
            }
            .map_err(|e| format!("Unable to open Anchor database: {e}"))?,
        );

        // Start fork monitor to update lifecycle state on fork transitions
        let lifecycle_rx = fork::monitor::spawn(
            fork_schedule.clone(),
            slot_clock.clone(),
            E::slots_per_epoch(),
            executor.clone(),
        )?;

        let (index_sync_tx, index_sync_rx) = unbounded_channel();

        // We create the channel here so that we can pass the receiver to the syncer. But we need to
        // delay starting the voluntary exit processor until we have created the validator store.
        let (exit_tx, exit_rx) = unbounded_channel();
        let voluntary_exit_tracker = Arc::new(VoluntaryExitTracker::new());

        // Start syncer
        let mut syncer = eth::SsvEventSyncer::new(
            database.clone(),
            index_sync_tx,
            exit_tx,
            slashing_protection.clone(),
            eth::Config {
                genesis_time,
                epoch_duration: spec
                    .get_slot_duration()
                    .checked_mul(
                        u32::try_from(E::slots_per_epoch())
                            .map_err(|_| "Slots per epoch exceeds u32")?,
                    )
                    .ok_or("Epoch duration overflow")?,
                chain_id: spec.deposit_chain_id,
                http_urls: config.execution_nodes.clone(),
                ws_url: config.execution_nodes_websocket,
                network: config.global_config.ssv_network.clone(),
            },
        )
        .await
        .map_err(|e| format!("Unable to create syncer: {e}"))?;

        // Startup may have replaced stale registry state. Only now let the indexer read it.
        start_validator_index_syncer(
            beacon_nodes.clone(),
            database.clone(),
            executor.clone(),
            index_sync_rx,
        );

        // Access to the sync status. This can be passed around to condition duties based on whether
        // we are synced.
        let is_synced = syncer.is_synced();

        if spec.is_gloas_scheduled() {
            executor.spawn(
                syncer.sync_fee_recipients(&config.execution_nodes),
                "fee_recipient_syncer",
            );
        }

        executor.spawn(
            async move {
                if let Err(e) = syncer.sync().await {
                    error!("Syncer failed: {e}");
                }
            },
            "syncer",
        );

        // Create operator ID wrapper that watches the database for our operator ID.
        // Follows the common pattern: pass OwnOperatorId to components, they call .get() only when
        // needed. This allows initialization before sync completes (which populates the ID from
        // chain).
        let operator_id = OwnOperatorId::new(database.watch());

        // Network sender/receiver - topic string and message bytes
        // The message sender determines the full topic string based on message slot (per SIP-43)
        let (network_tx, network_rx) = mpsc::channel::<(String, Vec<u8>)>(9001);

        let duties_tracker = Arc::new(DutiesTracker::new(
            voluntary_exit_tracker.clone(),
            beacon_nodes.clone(),
            spec.clone(),
            E::slots_per_epoch(),
            slot_clock.clone(),
            database.watch(),
        ));
        duties_tracker.clone().start(executor.clone());

        // Create operator doppelgänger protection if enabled (will be started after sync)
        let doppelganger_service = if config.operator_dg && config.impostor.is_none() {
            // Get current slot for slot-based detection baseline
            let startup_slot = slot_clock.now().ok_or_else(|| {
                "Failed to get current slot for doppelgänger protection".to_string()
            })?;

            Some(Arc::new(OperatorDoppelgangerService::new(
                operator_id.clone(),
                startup_slot,
                E::slots_per_epoch(),
                spec.get_slot_duration(),
            )))
        } else {
            None
        };

        // Start the subnet service now that we have slot_clock
        // This returns Arc<SubnetService> for message routing and topic event receiver for network
        let (subnet_service, topic_event_rx) = start_subnet_service::<_, E>(
            database.watch(),
            config.network.subscribe_all_subnets,
            config.network.disable_gossipsub_topic_scoring,
            &executor,
            slot_clock.clone(),
            spec.clone(),
            fork_schedule.clone(),
            lifecycle_rx.clone(),
        );

        // Create message validator after subnet_service (depends on it for fork-aware validation)
        let message_validator = Validator::new(
            database.watch(),
            E::slots_per_epoch(),
            spec.epochs_per_sync_committee_period.as_u64(),
            E::sync_committee_size(),
            duties_tracker.clone(),
            slot_clock.clone(),
            subnet_service.clone(),
            fork_schedule.clone(),
            spec.clone(),
            &executor,
        );

        let message_sender: Arc<dyn MessageSender> = if config.impostor.is_none() {
            Arc::new(NetworkMessageSender::new(
                message_sender::NetworkMessageSenderConfig {
                    processor: processor_senders.clone(),
                    network_tx: network_tx.clone(),
                    private_key: key.clone(),
                    operator_id: operator_id.clone(),
                    is_synced: is_synced.clone(),
                    subnet_service: subnet_service.clone(),
                    outbound_recorder: message_validator.clone(),
                },
            )?)
        } else {
            Arc::new(ImpostorMessageSender::new(
                network_tx.clone(),
                subnet_service.clone(),
            ))
        };

        // Create the signature collector
        let signature_collector = SignatureCollectorManager::new(
            processor_senders.clone(),
            operator_id.clone(),
            database.clone(),
            fork_schedule.clone(),
            E::slots_per_epoch(),
            message_sender.clone(),
            slot_clock.clone(),
        )
        .map_err(|e| format!("Unable to initialize signature collector manager: {e:?}"))?;

        // Create the qbft manager
        let qbft_manager = QbftManager::<E, _>::new(
            processor_senders.clone(),
            operator_id.clone(),
            slot_clock.clone(),
            message_sender,
            NonZeroU64::new(E::slots_per_epoch()).expect("slots_per_epoch is non-zero"),
            fork_schedule.clone(),
            spec.clone(),
        )
        .map_err(|e| format!("Unable to initialize qbft manager: {e:?}"))?;

        let (outcome_tx, outcome_rx) = mpsc::channel::<message_receiver::Outcome>(9000);

        let message_receiver = NetworkMessageReceiver::<E, _, _>::new(
            slot_clock.clone(),
            glamsterdam_epoch,
            processor_senders.clone(),
            qbft_manager.clone(),
            signature_collector.clone(),
            database.watch(),
            is_synced.clone(),
            outcome_tx,
            message_validator,
            doppelganger_service.clone(),
        );

        // Start the p2p network
        let mut network = Network::try_new::<E>(
            &config.network,
            topic_event_rx,
            network_rx,
            Arc::new(message_receiver),
            outcome_rx,
            executor.clone(),
            spec.clone(),
            fork_schedule.clone(),
            lifecycle_rx,
        )
        .await
        .map_err(|e| format!("Unable to start network: {e}"))?;

        let network_metrics_registry = network.take_metrics_registry();
        if let Some(metrics_state) = &http_metrics_shared_state {
            metrics_state.write().network_registry = network_metrics_registry;
        }

        // Spawn the network listening task
        executor.spawn(network.run::<E>(), "network");

        let validator_store = AnchorValidatorStore::<_, E, _>::new(
            database.clone(),
            Box::new(signature_collector),
            qbft_manager,
            slashing_protection,
            config.disable_slashing_protection,
            slot_clock.clone(),
            spec.clone(),
            genesis_validators_root,
            config.impostor.is_none().then_some(key),
            fork_schedule.clone(),
            config.gas_limit_override,
            config.gas_limit_epbs_override,
            gas_limit_schedule.clone(),
            config.builder_boost_factor,
            config.prefer_builder_proposals,
            config.proposer_delays,
            config.proposer_round_timeout,
            config.strict_mfp,
            is_synced.clone(),
            executor.clone(),
        );

        start_exit_processor(
            slot_clock.clone(),
            E::slots_per_epoch(),
            beacon_nodes.clone(),
            validator_store.clone(),
            exit_rx,
            executor.clone(),
            voluntary_exit_tracker.clone(),
        );

        let attestation_selection_proof_config = SelectionProofConfig {
            lookahead_slot: 0,
            computation_offset: Duration::ZERO,
            selections_endpoint: false,
            parallel_sign: true,
        };

        let sync_selection_proof_config = SelectionProofConfig {
            lookahead_slot: 1,
            ..attestation_selection_proof_config
        };

        let duties_service = Arc::new(
            DutiesServiceBuilder::new()
                .slot_clock(slot_clock.clone())
                .beacon_nodes(beacon_nodes.clone())
                .validator_store(validator_store.clone())
                .spec(spec.clone())
                .executor(executor.clone())
                .enable_high_validator_count_metrics(config.enable_high_validator_count_metrics)
                .attestation_selection_proof_config(attestation_selection_proof_config)
                .sync_selection_proof_config(sync_selection_proof_config)
                .build()?,
        );

        // Support preferences for duties the local producer sees even when the tracker disagrees.
        // Neither cache is guaranteed to be newer, so this supplies positive evidence only.
        let local_duties_service = duties_service.clone();
        duties_tracker
            .set_local_proposer_lookup(move |slot, pubkey| {
                local_proposer_assignment_at_slot(
                    &local_duties_service.proposers.read(),
                    E::slots_per_epoch(),
                    slot,
                    pubkey,
                )
            })
            .map_err(|e| e.to_string())?;

        // Update the metrics server.
        if let Some(ctx) = &http_metrics_shared_state {
            ctx.write().genesis_time = Some(genesis_time);
            ctx.write().duties_service = Some(duties_service.clone());
        }

        // Spawn notifier for logging and metrics
        spawn_notifier(
            duties_service.clone(),
            database.watch(),
            is_synced.clone(),
            doppelganger_service.clone(),
            executor.clone(),
            &spec,
        );

        // Wait for sync to complete before starting services
        info!("Waiting for sync to complete before starting services...");
        is_synced
            .clone()
            .wait_for(|&is_synced| is_synced)
            .await
            .map_err(|_| "Sync watch channel closed")?;
        info!("Sync complete, starting services...");

        // Block client startup during operator doppelgänger monitoring period (now that sync
        // is complete and operator ID available). During this period, incoming messages are
        // checked for twins and duties services won't start until monitoring completes.
        if let Some(service) = &doppelganger_service {
            service
                .monitor_blocking(config.operator_dg_wait_epochs)
                .await?;
        }

        // `BlockServiceBuilder::build()` requires both a `BuilderStore` and a `RequestAuthCache`.
        // The store was validated before service startup. This single cache is clone-shared
        // between block production and the builder-preferences service, whose per-slot tick is
        // the cache's only `prune()` caller.
        let request_auth_cache = RequestAuthCache::default();
        let mut block_service_builder = BlockServiceBuilder::new()
            .stateless_block_production(true)
            .slot_clock(slot_clock.clone())
            .validator_store(validator_store.clone())
            .beacon_nodes(beacon_nodes.clone())
            .executor(executor.clone())
            .chain_spec(spec.clone())
            .configured_builders(configured_builders.clone())
            .request_auth_cache(request_auth_cache.clone());

        // If we have proposer nodes, add them to the block service builder.
        if proposer_nodes.num_total().await > 0 {
            block_service_builder = block_service_builder.proposer_nodes(proposer_nodes.clone());
        }

        let block_service = block_service_builder.build()?;

        let attestation_service = AttestationServiceBuilder::new()
            .duties_service(duties_service.clone())
            .slot_clock(slot_clock.clone())
            .validator_store(validator_store.clone())
            .beacon_nodes(beacon_nodes.clone())
            .executor(executor.clone())
            .chain_spec(spec.clone())
            .head_monitor_rx(attestation_head_monitor_rx)
            .build()?;

        let preparation_service = PreparationServiceBuilder::new()
            .slot_clock(slot_clock.clone())
            .validator_store(validator_store.clone())
            .beacon_nodes(beacon_nodes.clone())
            .executor(executor.clone())
            .validator_registration_batch_size(500)
            .build()?;

        let registration_service = RegistrationService::new(
            validator_store.clone(),
            slot_clock.clone(),
            beacon_nodes.clone(),
            executor.clone(),
        );

        let sync_committee_service = SyncCommitteeService::new(
            duties_service.clone(),
            validator_store.clone(),
            slot_clock.clone(),
            beacon_nodes.clone(),
            executor.clone(),
            sync_head_monitor_rx,
        );

        if config.with_weighted_attestation_data && num_nodes < 2 {
            warn!(
                "Weighted attestation data enabled with only {} beacon node. \
                 WAD is only useful with multiple beacon nodes.",
                num_nodes
            );
        }

        let metadata_service = MetadataService::new(
            duties_service.clone(),
            validator_store.clone(),
            slot_clock.clone(),
            beacon_nodes.clone(),
            executor.clone(),
            spec.clone(),
            config.with_weighted_attestation_data,
        );

        // We use `SLOTS_PER_EPOCH` as the capacity of the block notification channel, because
        // we don't expect notifications to be delayed by more than a single slot, let alone a
        // whole epoch!
        let channel_capacity = E::slots_per_epoch() as usize;
        let (block_service_tx, block_service_rx) = mpsc::channel(channel_capacity);

        duties_service::start_update_service(duties_service.clone(), block_service_tx);

        block_service
            .start_update_service(block_service_rx)
            .map_err(|e| format!("Unable to start block service: {e}"))?;

        attestation_service
            .start_update_service(&spec)
            .map_err(|e| format!("Unable to start attestation service: {e}"))?;

        sync_committee_service
            .start_update_service(&spec)
            .map_err(|e| format!("Unable to start sync committee service: {e}"))?;

        metadata_service
            .start_update_service(metadata_head_monitor_rx)
            .map_err(|e| format!("Unable to start metadata service: {e}"))?;

        preparation_service
            .start_proposer_prepare_service(&spec)
            .map_err(|e| format!("Unable to start preparation service: {e}"))?;

        registration_service
            .start_validator_registration_service(&spec)
            .map_err(|e| format!("Unable to start validator registration service: {e}"))?;

        // The proposer delays do not fall back to each other, so a pre-Gloas-only configuration
        // silently loses its delay at the fork. Warn at startup, but only on networks where
        // Gloas is actually scheduled; anywhere else this would be a permanent false alarm.
        if spec.is_gloas_scheduled()
            && !config.proposer_delays.pre_gloas.is_zero()
            && config.proposer_delays.gloas.is_zero()
        {
            warn!(
                "--proposer-delay-ms is set but --proposer-delay-epbs-ms is not: the delay will \
                 stop applying at the Gloas (ePBS) fork. Set --proposer-delay-epbs-ms to keep a \
                 delay after it."
            );
        }

        // PTC payload-attestation duty (Gloas / ePBS). Start only when Gloas is scheduled,
        // mirroring LH's VC (validator_client/src/lib.rs:657). The service also self-gates per
        // slot on `gloas_enabled()`, but gating the start avoids spawning a perpetual idle task
        // on networks where Gloas is not scheduled.
        if spec.is_gloas_scheduled() {
            PayloadAttestationService::new(
                duties_service.clone(),
                validator_store.clone(),
                slot_clock.clone(),
                beacon_nodes.clone(),
                executor.clone(),
                spec.clone(),
                payload_available_rx,
            )
            .start_update_service()
            .map_err(|e| format!("Unable to start payload attestation service: {e}"))?;

            if let (Some(slot), Some(gloas_epoch)) =
                (slot_clock.now_or_genesis(), spec.gloas_fork_epoch)
            {
                let current_epoch = slot.epoch(E::slots_per_epoch());
                let first_relevant_epoch = current_epoch.max(gloas_epoch);
                validator_store.log_proposer_preference_gas_limit(first_relevant_epoch);
                if pre_gloas_gas_limit_ignored(
                    config.gas_limit_override,
                    current_epoch,
                    gloas_epoch,
                ) {
                    warn!(
                        configured_gas_limit = config.gas_limit_override,
                        scheduled_gas_limit = gas_limit_schedule.gas_limit_for_epoch(current_epoch),
                        "--gas-limit has no effect from the Gloas fork on: it applies only to \
                         validator registrations. Proposer preferences follow the SSV schedule \
                         unless --gas-limit-epbs is set; set it only to keep an override that \
                         every operator in the committee shares"
                    );
                }
                if let Some(override_limit) = config.gas_limit_epbs_override {
                    warn_gas_limit_differs_from_schedule(
                        override_limit,
                        gas_limit_schedule,
                        first_relevant_epoch,
                    );
                }
            }

            ProposerPreferencesService::new(
                duties_service.clone(),
                validator_store.clone(),
                slot_clock.clone(),
                beacon_nodes.clone(),
                executor.clone(),
                spec.clone(),
            )
            .start_update_service()
            .map_err(|e| format!("Unable to start proposer preferences service: {e}"))?;

            // Publishes signed builder preferences ahead of time for known proposal duties
            // (current and next epoch) and prunes the shared request-auth cache each slot.
            BuilderPreferencesService::new(
                duties_service.clone(),
                validator_store.clone(),
                slot_clock.clone(),
                beacon_nodes.clone(),
                configured_builders,
                request_auth_cache,
                executor.clone(),
                spec.clone(),
            )
            .start_update_service()
            .map_err(|e| format!("Unable to start builder preferences service: {e}"))?;
        }

        http_api_shared_state.write().database_state = Some(database.watch());

        if !config.disable_latency_measurement_service {
            start_latency_service(executor.clone(), slot_clock.clone(), beacon_nodes.clone());
        }

        Ok(())
    }
}

async fn init_from_beacon_node<E: EthSpec>(
    beacon_nodes: &BeaconNodeFallback<SystemTimeSlotClock>,
    proposer_nodes: &BeaconNodeFallback<SystemTimeSlotClock>,
) -> Result<(u64, Hash256), String> {
    const RETRY_DELAY: Duration = Duration::from_secs(2);

    loop {
        beacon_nodes.update_all_candidates::<E>().await;
        proposer_nodes.update_all_candidates::<E>().await;

        let num_available = beacon_nodes.num_available().await;
        let num_total = beacon_nodes.num_total().await;

        let proposer_available = proposer_nodes.num_available().await;
        let proposer_total = proposer_nodes.num_total().await;

        if proposer_total > 0 && proposer_available == 0 {
            warn!(
                retry_in = format!("{} seconds", RETRY_DELAY.as_secs()),
                total_proposers = proposer_total,
                available_proposers = proposer_available,
                total_beacon_nodes = num_total,
                available_beacon_nodes = num_available,
                "Unable to connect to a proposer node"
            );
        }

        if num_available > 0 && proposer_available == 0 {
            info!(
                total = num_total,
                available = num_available,
                "Initialized beacon node connections"
            );
            break;
        } else if num_available > 0 {
            info!(
                total = num_total,
                available = num_available,
                proposers_available = proposer_available,
                proposers_total = proposer_total,
                "Initialized beacon node connections"
            );
            break;
        } else {
            warn!(
                retry_in = format!("{} seconds", RETRY_DELAY.as_secs()),
                total = num_total,
                available = num_available,
                "Unable to connect to a beacon node"
            );
            sleep(RETRY_DELAY).await;
        }
    }

    let genesis = loop {
        match beacon_nodes
            .first_success(|node| async move { node.get_beacon_genesis().await })
            .await
        {
            Ok(genesis) => break genesis.data,
            Err(errors) => {
                // Search for a 404 error which indicates that genesis has not yet
                // occurred.
                if errors
                    .0
                    .iter()
                    .filter_map(|(_, e)| e.request_failure())
                    .any(|e| e.status() == Some(reqwest::StatusCode::NOT_FOUND))
                {
                    info!("Waiting for genesis");
                } else {
                    error!(
                        error = ?errors.0,
                        "Errors polling beacon node",
                    );
                }
            }
        }

        sleep(RETRY_DELAY).await;
    };

    Ok((genesis.genesis_time, genesis.genesis_validators_root))
}

fn gossip_message_id_v2_activation<E: EthSpec>(
    epoch: Option<u64>,
    slot_clock: &impl SlotClock,
) -> Result<Option<Duration>, String> {
    let Some(epoch) = epoch else {
        return Ok(None);
    };
    if epoch == 0 {
        // Go treats the wall-clock epoch as zero before genesis.
        return Ok(Some(Duration::ZERO));
    }
    epoch
        .checked_mul(E::slots_per_epoch())
        .and_then(|slots| {
            // The receiver must be able to represent the absolute activation slot too.
            slot_clock.genesis_slot().as_u64().checked_add(slots)?;
            let offset = eth::checked_fork_offset(slot_clock.slot_duration(), slots)?;
            slot_clock.genesis_duration().checked_add(offset)
        })
        .map(Some)
        .ok_or_else(|| {
            format!(
                "SSV Glamsterdam fork epoch {epoch} (from --glamsterdam-epoch or \
                 glamsterdam_epoch.txt) is too far in the future to schedule on this network"
            )
        })
}

async fn wait_for_genesis(genesis_time: u64) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("Unable to read system time: {e:?}"))?;
    let genesis_time = Duration::from_secs(genesis_time);

    // Sleep until genesis, or not at all if `now >= genesis_time`
    let genesis_sleep = sleep(genesis_time.saturating_sub(now));
    tokio::pin!(genesis_sleep);
    let mut log_interval = interval(Duration::from_secs(30));

    loop {
        select! {
            biased;
            _ = &mut genesis_sleep => break,
            _ = log_interval.tick() => {
                let seconds_to_wait = genesis_sleep.deadline().duration_since(Instant::now()).as_secs();
                info!(seconds_to_wait, "Waiting for genesis");
            },
        }
    }

    info!("Genesis has occurred");
    Ok(())
}

pub fn load_pem_certificate<P: AsRef<Path>>(pem_path: P) -> Result<Certificate, String> {
    let mut buf = Vec::new();
    File::open(&pem_path)
        .map_err(|e| format!("Unable to open certificate path: {e}"))?
        .read_to_end(&mut buf)
        .map_err(|e| format!("Unable to read certificate file: {e}"))?;
    Certificate::from_pem(&buf).map_err(|e| format!("Unable to parse certificate: {e}"))
}

#[cfg(test)]
mod registry_database_tests;

#[cfg(test)]
mod gossip_message_id_v2_activation_tests {
    use slot_clock::ManualSlotClock;
    use types::MinimalEthSpec;

    use super::*;

    const GENESIS_TIME: Duration = Duration::from_secs(120);
    const SLOT_DURATION_SECONDS: u64 = 12;

    fn clock() -> ManualSlotClock {
        ManualSlotClock::new(
            Slot::new(100),
            GENESIS_TIME,
            Duration::from_secs(SLOT_DURATION_SECONDS),
        )
    }

    #[test]
    fn gossip_message_id_v2_activation_distinguishes_unset_from_epoch_zero() {
        let clock = clock();
        assert_eq!(
            gossip_message_id_v2_activation::<MinimalEthSpec>(None, &clock),
            Ok(None)
        );
        assert_eq!(
            gossip_message_id_v2_activation::<MinimalEthSpec>(Some(0), &clock),
            Ok(Some(Duration::ZERO))
        );
    }

    #[test]
    fn gossip_message_id_v2_activation_uses_the_clock_genesis() {
        let clock = clock();
        let epoch = 2;
        let epoch_duration =
            Duration::from_secs(MinimalEthSpec::slots_per_epoch() * SLOT_DURATION_SECONDS);
        assert_eq!(
            gossip_message_id_v2_activation::<MinimalEthSpec>(Some(epoch), &clock),
            Ok(Some(GENESIS_TIME + epoch_duration * 2))
        );
    }

    #[test]
    fn gossip_message_id_v2_activation_handles_more_than_u32_elapsed_slots() {
        let clock = ManualSlotClock::new(Slot::new(100), GENESIS_TIME, Duration::from_secs(1));
        assert_eq!(
            gossip_message_id_v2_activation::<types::MainnetEthSpec>(Some(134_217_728), &clock),
            Ok(Some(Duration::from_secs(4_294_967_416)))
        );
    }

    #[test]
    fn gossip_message_id_v2_activation_preserves_subsecond_precision() {
        let clock = ManualSlotClock::new(
            Slot::new(100),
            Duration::from_millis(120_250),
            Duration::from_millis(47),
        );
        assert_eq!(
            gossip_message_id_v2_activation::<types::MainnetEthSpec>(Some(1), &clock),
            Ok(Some(Duration::from_millis(121_754)))
        );
    }

    #[test]
    fn gossip_message_id_v2_activation_checks_absolute_slot_and_time_overflow() {
        for (genesis_slot, genesis_time) in [
            (u64::MAX - 31, GENESIS_TIME),
            (0, Duration::MAX - Duration::from_secs(31)),
        ] {
            let clock = ManualSlotClock::new(
                Slot::new(genesis_slot),
                genesis_time,
                Duration::from_secs(1),
            );
            assert!(
                gossip_message_id_v2_activation::<types::MainnetEthSpec>(Some(1), &clock).is_err()
            );
        }
    }

    #[test]
    fn gossip_message_id_v2_activation_rejects_an_unrepresentable_epoch() {
        assert!(
            gossip_message_id_v2_activation::<MinimalEthSpec>(Some(u64::MAX), &clock()).is_err()
        );
    }
}

#[cfg(test)]
mod local_proposer_tests {
    use super::*;

    const SLOTS_PER_EPOCH: u64 = 32;
    const DUTY_SLOT: Slot = Slot::new(SLOTS_PER_EPOCH);

    #[test]
    fn test_local_proposer_assignment_requires_exact_live_epoch_slot_and_pubkey() {
        // Arrange: create the lookup before any local duty rows exist, as at client startup.
        let proposers = Arc::new(RwLock::new(HashMap::new()));
        let local_proposers = proposers.clone();
        let lookup = move |slot, pubkey: &PublicKeyBytes| {
            local_proposer_assignment_at_slot(
                &local_proposers.read(),
                SLOTS_PER_EPOCH,
                slot,
                pubkey,
            )
        };
        let validator_x = bls::Keypair::random().pk.compress();
        let validator_y = bls::Keypair::random().pk.compress();
        let epoch = DUTY_SLOT.epoch(SLOTS_PER_EPOCH);
        assert!(!lookup(DUTY_SLOT, &validator_x));

        // Act: a matching row under the wrong epoch key must not count as local evidence.
        proposers.write().insert(
            epoch + 1,
            (
                Hash256::ZERO,
                vec![ProposerData {
                    pubkey: validator_x,
                    validator_index: 0,
                    slot: DUTY_SLOT,
                }],
            ),
        );

        // Assert: the query must select the duty slot's epoch before matching rows.
        assert!(!lookup(DUTY_SLOT, &validator_x));

        // Act: in the correct epoch, X has a different slot and Y has the requested slot.
        proposers.write().insert(
            epoch,
            (
                Hash256::ZERO,
                vec![
                    ProposerData {
                        pubkey: validator_x,
                        validator_index: 0,
                        slot: DUTY_SLOT + 1,
                    },
                    ProposerData {
                        pubkey: validator_y,
                        validator_index: 1,
                        slot: DUTY_SLOT,
                    },
                ],
            ),
        );

        // Assert: neither row matches both the requested slot and validator pubkey.
        assert!(!lookup(DUTY_SLOT, &validator_x));

        // Act: a later local cache update supplies the exact row after lookup construction.
        proposers
            .write()
            .get_mut(&epoch)
            .unwrap()
            .1
            .push(ProposerData {
                pubkey: validator_x,
                validator_index: 0,
                slot: DUTY_SLOT,
            });

        // Assert: the existing lookup reads the current cache, not a startup snapshot.
        assert!(lookup(DUTY_SLOT, &validator_x));
    }
}

#[cfg(test)]
mod pre_gloas_gas_limit_tests {
    use super::*;

    #[test]
    fn pre_gloas_gas_limit_ignored_only_for_nonzero_limit_from_gloas() {
        let gloas_epoch = Epoch::new(10);
        for (configured_gas_limit, expected_from_gloas) in
            [(None, false), (Some(0), false), (Some(60_000_000), true)]
        {
            for (current_epoch, from_gloas) in [
                (gloas_epoch - 1, false),
                (gloas_epoch, true),
                (gloas_epoch + 1, true),
            ] {
                assert_eq!(
                    pre_gloas_gas_limit_ignored(configured_gas_limit, current_epoch, gloas_epoch),
                    from_gloas && expected_from_gloas,
                    "gas limit {configured_gas_limit:?} at epoch {current_epoch}"
                );
            }
        }
    }
}

#[cfg(test)]
mod differing_schedule_entry_tests {
    use super::*;

    #[test]
    fn differing_schedule_entry_prefers_entry_in_force_then_earliest_upcoming() {
        const CONFIGURED: u64 = 100_000_000;
        const LOWER: u64 = 90_000_000;
        const HIGHER: u64 = 200_000_000;
        const HIGHEST: u64 = 300_000_000;
        // Every case is evaluated at this epoch, between the entries at 10 and 20.
        let epoch = Epoch::new(15);

        // An entry as (epoch, gas limit).
        type Entry = (u64, u64);
        // (case, configured gas limit, schedule, expected entry)
        let cases: [(&str, u64, &[Entry], Option<Entry>); 9] = [
            ("zero is not an override", 0, &[(10, HIGHER)], None),
            ("equal to current", CONFIGURED, &[(10, CONFIGURED)], None),
            (
                "below current",
                CONFIGURED,
                &[(10, HIGHER)],
                Some((10, HIGHER)),
            ),
            (
                "above current",
                CONFIGURED,
                &[(10, LOWER)],
                Some((10, LOWER)),
            ),
            (
                "equal to current, later entry differs",
                CONFIGURED,
                &[(10, CONFIGURED), (20, HIGHER)],
                Some((20, HIGHER)),
            ),
            (
                "two upcoming entries differ",
                CONFIGURED,
                &[(10, CONFIGURED), (20, HIGHER), (30, HIGHEST)],
                Some((20, HIGHER)),
            ),
            (
                "upcoming entry equal, later one differs",
                CONFIGURED,
                &[(10, CONFIGURED), (20, CONFIGURED), (30, HIGHEST)],
                Some((30, HIGHEST)),
            ),
            ("empty schedule", CONFIGURED, &[], None),
            (
                "before the first entry, which differs",
                CONFIGURED,
                &[(20, HIGHER)],
                Some((20, HIGHER)),
            ),
        ];

        for (case, configured_gas_limit, entries, expected) in cases {
            let entry = |&(epoch, gas_limit): &Entry| GasLimitScheduleEntry {
                epoch: Epoch::new(epoch),
                gas_limit,
            };
            let schedule = GasLimitSchedule::new(entries.iter().map(entry).collect());
            let expected = expected.as_ref().map(entry);

            assert_eq!(
                differing_schedule_entry(configured_gas_limit, &schedule, epoch),
                expected.as_ref(),
                "{case}"
            );
        }
    }
}
