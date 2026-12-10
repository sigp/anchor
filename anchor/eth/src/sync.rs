use std::{
    cmp::min,
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use alloy::{
    eips::BlockNumberOrTag,
    primitives::Address,
    providers::{Provider, ProviderBuilder, RootProvider, WsConnect},
    rpc::types::{Filter, Header, Log, SyncStatus},
    sol_types::SolEvent,
    transports::{RpcError, TransportError, TransportErrorKind},
};
use database::{NetworkDatabase, SlashingProtection};
use futures::{Stream, StreamExt, stream::FuturesOrdered};
use reqwest::Url;
use sensitive_url::SensitiveUrl;
use ssv_network_config::SsvNetworkConfig;
use tokio::{
    select,
    sync::watch,
    task::spawn_blocking,
    time::{Duration, timeout},
};
use tracing::{debug, error, info, instrument, trace, warn};

use crate::{
    error::ExecutionError,
    event_processor::{EventProcessor, Mode},
    fee_recipient_sync::FeeRecipientSyncer,
    generated::SSVContract,
    index_sync, metrics,
    registration_lookup::{
        RPC_TIMEOUT, RegistrationLookup, activation_time, has_registration, timestamp_by_number,
    },
    registry_schedule::ensure_registry_schedule,
    util::{fee_history_http_providers, http_for_registry},
    voluntary_exit_processor::ExitTx,
};

/// SSV contract events needed to come up to date with the network
const SSV_EVENTS: &[&str] = &[
    // event OperatorAdded(uint64 indexed operatorId, address indexed owner, bytes publicKey,
    // uint256 fee);
    SSVContract::OperatorAdded::SIGNATURE,
    // event OperatorRemoved(uint64 indexed operatorId);
    SSVContract::OperatorRemoved::SIGNATURE,
    // event ValidatorAdded(address indexed owner, uint64[] operatorIds, bytes publicKey, bytes
    // shares, Cluster cluster);
    SSVContract::ValidatorAdded::SIGNATURE,
    // event ValidatorRemoved(address indexed owner, uint64[] operatorIds, bytes publicKey,
    // Cluster cluster);
    SSVContract::ValidatorRemoved::SIGNATURE,
    // event ClusterLiquidated(address indexed owner, uint64[] operatorIds, Cluster cluster);
    SSVContract::ClusterLiquidated::SIGNATURE,
    // event ClusterReactivated(address indexed owner, uint64[] operatorIds, Cluster cluster);
    SSVContract::ClusterReactivated::SIGNATURE,
    // event FeeRecipientAddressUpdated(address indexed owner, address recipientAddress);
    SSVContract::FeeRecipientAddressUpdated::SIGNATURE,
    // event ValidatorExited(address indexed owner, uint64[] operatorIds, bytes publicKey);
    SSVContract::ValidatorExited::SIGNATURE,
];

/// SSV contract events that provide information for keysplitting
const KEYSPLIT_EVENTS: &[&str] = &[
    // Provides operator information
    SSVContract::OperatorAdded::SIGNATURE,
    // Provides nonce information
    SSVContract::ValidatorAdded::SIGNATURE,
];

/// Batch size for log fetching
pub(super) const BATCH_SIZE: u64 = 10000;

#[derive(Clone, Copy, Debug)]
pub(super) enum LogRequestTimeout {
    Propagate,
    Subdivide,
}

impl LogRequestTimeout {
    fn should_subdivide(self, error: &TransportError) -> bool {
        match error {
            RpcError::Transport(TransportErrorKind::HttpError(_)) | RpcError::ErrorResp(_) => true,
            // Fee history uses a total request deadline. A slow log query can succeed in halves.
            RpcError::Transport(TransportErrorKind::Custom(source))
                if matches!(self, Self::Subdivide) =>
            {
                source
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(|error| error.is_timeout() && !error.is_connect())
            }
            _ => false,
        }
    }
}

/// Log after this many batches have been processed
const LOG_AFTER_BATCHES: u64 = 50;

/// Number of batches to fetch concurrently
const FETCH_CONCURRENT: usize = 50;

/// Exponential backoff constants
const INITIAL_BACKOFF_MS: u64 = 100; // Start with 100ms delay
const MAX_BACKOFF_MS: u64 = 30_000; // Don't wait longer than 30 seconds

// Block follow distance
pub(super) const FOLLOW_DISTANCE: u64 = 8;

// Maximum time to wait for the next block on the live `subscribe_blocks` stream
// before assuming the WebSocket has gone stale and forcing a full reconnect.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

// Sole producer of the idle-timeout `WsError` so a unit test can pin the variant.
fn record_idle_timeout() -> ExecutionError {
    metrics::inc_counter_vec(&metrics::EXECUTION_CONNECTION_ERRORS, &["ws_idle_timeout"]);
    ExecutionError::WsError(format!(
        "WebSocket idle for more than {}s, forcing full reconnect",
        STREAM_IDLE_TIMEOUT.as_secs()
    ))
}

async fn next_block_or_timeout<S>(stream: &mut S) -> Result<Option<Header>, ExecutionError>
where
    S: Stream<Item = Header> + Unpin,
{
    timeout(STREAM_IDLE_TIMEOUT, stream.next())
        .await
        .map_err(|_| record_idle_timeout())
}

// Connection timeout duration
pub const CONNECT_TIMEOUT: u64 = 10;

/// The maximum number of operators a validator can have
/// https://github.com/ssvlabs/ssv/blob/07095fe31e3ded288af722a9c521117980585d95/eth/eventhandler/validation.go#L15
pub const MAX_OPERATORS: usize = 13;

pub const SYNC_RECHECK_INTERVAL: Duration = Duration::from_secs(10);

// TODO: allow specification of multiple URLs
#[derive(Debug)]
pub struct Config {
    pub chain_id: u64,
    pub genesis_time: u64,
    pub epoch_duration: Duration,
    pub http_urls: Vec<SensitiveUrl>,
    pub ws_url: SensitiveUrl,
    pub network: SsvNetworkConfig,
}

/// Client for interacting with the SSV contract on Ethereum L1
///
/// Manages connections to the L1 and monitors SSV contract events to track the state of validator
/// and operators. Provides both historical synchronization and live event monitoring
pub struct SsvEventSyncer {
    /// Http client connected to the L1 to fetch historical SSV event information
    rpc_client: RootProvider,
    block_time_sources: Vec<RootProvider>,
    /// Websocket client connected to L1 to stream live SSV event information
    ws_client: RootProvider,
    /// Websocket connection url
    ws_url: String,
    expected_chain_id: Option<u64>,
    /// Event processor for logs
    event_processor: EventProcessor,
    registration_lookup: RegistrationLookup,
    /// The network the node is connected to
    network: SsvNetworkConfig,
    /// Current sync status
    is_synced: watch::Sender<bool>,
}

impl SsvEventSyncer {
    #[instrument(skip(db, config, slashing_protection), level = "debug")]
    /// Create a new SsvEventSyncer to sync all of the events from the chain
    pub async fn new(
        db: Arc<NetworkDatabase>,
        index_sync_tx: index_sync::Tx,
        exit_tx: ExitTx,
        slashing_protection: Arc<dyn SlashingProtection>,
        config: Config,
    ) -> Result<Self, ExecutionError> {
        info!("Creating new SSV Event Syncer");

        // Construct the rpc provider

        let epoch = config.network.glamsterdam_epoch;
        let start_time = |epoch| activation_time(config.genesis_time, config.epoch_duration, epoch);
        let activation = epoch
            .map(|epoch| {
                start_time(epoch).ok_or_else(|| {
                    ExecutionError::SyncError(format!("Invalid Glamsterdam epoch {epoch}"))
                })
            })
            .transpose()?;
        // Removing a schedule can trigger a reset. On a subsequent restart both epochs
        // can be unset, but the outstanding recovery must still use the configured chain.
        let (last, stored) = db
            .registry_progress()
            .map_err(|error| ExecutionError::Database(error.to_string()))?;
        let previous_epoch = stored
            .filter(|schedule| last.min(schedule.covered_block) > 0)
            .and_then(|schedule| schedule.epoch);
        let verify_chain = epoch.is_some()
            || previous_epoch.is_some()
            || db
                .registry_recovery_target()
                .map_err(|error| ExecutionError::Database(error.to_string()))?
                .is_some();
        let expected_chain_id = verify_chain.then_some(config.chain_id);
        if expected_chain_id == Some(0) {
            return Err(ExecutionError::SyncError(
                "Registry schedule verification and recovery require an execution chain ID".into(),
            ));
        }
        let (rpc_client, block_time_sources) =
            http_for_registry(&config.http_urls, expected_chain_id);
        Self::check_chain_id(&rpc_client, expected_chain_id).await?;

        // Construct Websocket Provider
        let ws = WsConnect::new(config.ws_url.expose_full().as_str());
        let ws_client = ProviderBuilder::default()
            .connect_ws(ws)
            .await
            .map_err(|e| {
                ExecutionError::SyncError(format!("Failed to bind to WS: {}, {}", config.ws_url, e))
            })?;
        Self::check_chain_id(&ws_client, expected_chain_id).await?;
        debug!("Created ws client");

        // Construct an EventProcessor with access to the DB
        ensure_registry_schedule(
            &db,
            (last, stored),
            config.network.ssv_contract_block,
            epoch,
            |epoch, timestamp| start_time(epoch).is_some_and(|start| timestamp >= start),
            |number| timestamp_by_number(&block_time_sources, number),
        )
        .await?;
        info!(
            scheduled = epoch.is_some(),
            glamsterdam_epoch = epoch,
            activation_timestamp = activation,
            configured_chain_id = config.chain_id,
            "Using registration proof schedule"
        );
        let mut event_processor = EventProcessor::new(
            db.clone(),
            Mode::Node {
                index_sync_tx,
                exit_tx,
                slashing_protection,
            },
        );
        if let Some(epoch) = epoch {
            event_processor = event_processor.with_registration_fork(
                epoch,
                config.chain_id,
                config.network.ssv_contract,
            );
        }
        debug!("Created event processor - done");

        Ok(Self {
            rpc_client,
            ws_client,
            block_time_sources,
            expected_chain_id,
            ws_url: config.ws_url.expose_full().clone().into(),
            event_processor,
            registration_lookup: RegistrationLookup::new(activation),
            network: config.network,
            is_synced: watch::channel(false).0,
        })
    }

    async fn check_chain_id(
        provider: &RootProvider,
        expected: Option<u64>,
    ) -> Result<(), ExecutionError> {
        if let Some(expected) = expected {
            let actual = timeout(RPC_TIMEOUT, provider.get_chain_id())
                .await
                .map_err(|_| ExecutionError::RpcError("Timed out checking EL chain ID".into()))?
                .map_err(|e| ExecutionError::RpcError(format!("Checking EL chain ID: {e}")))?;
            if actual != expected {
                return Err(ExecutionError::SyncError(format!(
                    "EL chain ID {actual} differs from configured chain ID {expected}"
                )));
            }
        }
        Ok(())
    }

    /// Create a new event syncer for a keysplit sync
    pub fn new_keysplit(
        db: Arc<NetworkDatabase>,
        rpc_endpoint: String,
        network: SsvNetworkConfig,
    ) -> Self {
        let http_url: Url = rpc_endpoint.parse().expect("Failed to parse HTTP URL");
        let rpc_client = ProviderBuilder::default().connect_http(http_url.clone());

        let event_processor = EventProcessor::new(db, Mode::KeySplit);

        // This does not perform a live sync, so we just want to mock websocket fields. This helps
        // so that we don't have to switch the ws fields to Option and clutter up the rest of the
        // application unnecessarily
        let ws_url = String::from("");
        let ws_client = ProviderBuilder::default().connect_http(http_url);

        Self {
            rpc_client,
            ws_client,
            ws_url,
            block_time_sources: Vec::new(),
            expected_chain_id: None,
            event_processor,
            network,
            registration_lookup: RegistrationLookup::default(),
            is_synced: watch::channel(false).0,
        }
    }

    // Perform a historical keysplit sync. A keysplit sync is a normal sync that only fetches
    // OperatorAdded and Validator Added events
    pub async fn keysplit_sync(&mut self) {
        let contract_address = self.network.ssv_contract;
        let deployment_block = self.network.ssv_contract_block;

        // Historical sync with disconnect handling
        loop {
            match self
                .historical_sync(contract_address, deployment_block, KEYSPLIT_EVENTS)
                .await
            {
                Ok(_) => return,
                Err(e) => {
                    error!(?e, "Sync failed, attempting recovery");
                    if let ExecutionError::RpcError(e) = e {
                        warn!("Rpc error: {e}");
                        self.troubleshoot_rpc().await
                    }
                }
            }
        }
    }

    // Get access to the current status of the sync
    pub fn is_synced(&self) -> watch::Receiver<bool> {
        self.is_synced.subscribe()
    }

    /// Index fees independently of the shared registry sync and its readiness flag.
    pub fn sync_fee_recipients(
        &self,
        http_urls: &[SensitiveUrl],
    ) -> impl Future<Output = ()> + Send + 'static {
        FeeRecipientSyncer {
            providers: fee_history_http_providers(http_urls, self.expected_chain_id),
            db: self.event_processor.db.clone(),
            contract: self.network.ssv_contract,
            deployment_block: self.network.ssv_contract_block,
        }
        .run()
    }

    #[instrument(skip(self), level = "debug")]
    /// Try to perform both a historical and live sync from the chain
    pub async fn sync(&mut self) -> Result<(), ExecutionError> {
        info!("Starting SSV event sync");
        // Get network specific contract information
        let contract_address = self.network.ssv_contract;
        let deployment_block = self.network.ssv_contract_block;

        info!(
            ?contract_address,
            deployment_block, "Using contract configuration"
        );
        loop {
            match self.try_sync(contract_address, deployment_block).await {
                Ok(_) => unreachable!("Sync should never finish successfully"),
                Err(e) => {
                    error!(?e, "Sync failed, attempting recovery");
                    self.is_synced.send_replace(false);
                    metrics::set_gauge(&metrics::EXECUTION_SYNC_STATUS, 0);

                    match e {
                        ExecutionError::WsError(e) => {
                            warn!("Websocket error: {e}");
                            self.troubleshoot_ws().await;
                        }
                        ExecutionError::RpcError(e) => {
                            warn!("Rpc error: {e}");
                            self.troubleshoot_rpc().await
                        }
                        _ => {} // these are logged where they occur
                    }
                }
            }
        }
    }

    // When we encounter a rpc error, keep polling until success
    async fn troubleshoot_rpc(&self) {
        info!("Attempting to reconnect to rpc");
        metrics::inc_counter_vec(&metrics::EXECUTION_CONNECTION_ERRORS, &["rpc"]);

        let mut retry_count = 0;
        let mut current_backoff_ms = INITIAL_BACKOFF_MS;

        while let Err(error) = self.rpc_client.get_block_number().await {
            warn!(?error, "RPC Error");
            self.apply_backoff(&mut retry_count, &mut current_backoff_ms)
                .await;
        }
    }

    // When we encounter a ws error, keep trying to connect until success
    pub async fn troubleshoot_ws(&mut self) {
        info!("Attempting to reconnect to ws");
        metrics::inc_counter_vec(&metrics::EXECUTION_CONNECTION_ERRORS, &["websocket"]);

        let mut retry_count = 0;
        let mut current_backoff_ms = INITIAL_BACKOFF_MS;

        loop {
            let ws = WsConnect::new(&self.ws_url);
            if let Ok(ws_client) = ProviderBuilder::default().connect_ws(ws).await {
                match Self::check_chain_id(&ws_client, self.expected_chain_id).await {
                    Ok(()) => {
                        self.ws_client = ws_client;
                        break;
                    }
                    Err(err) => {
                        // A mismatch describes only the chain IDs. Transport errors may contain
                        // credentials from an endpoint URL.
                        let reason = match &err {
                            ExecutionError::SyncError(mismatch) => mismatch.as_str(),
                            _ => "Could not retrieve the execution chain ID",
                        };
                        warn!(
                            expected_chain_id = self.expected_chain_id,
                            reason, "WebSocket reconnect failed chain ID verification"
                        );
                    }
                }
            }
            // unsuccessful, backoff
            self.apply_backoff(&mut retry_count, &mut current_backoff_ms)
                .await;
        }
    }

    // Exponential backoff with cap
    pub async fn apply_backoff(&self, retry_count: &mut i32, current_backoff_ms: &mut u64) {
        metrics::inc_counter_vec(
            &metrics::EXECUTION_BACKOFF_ATTEMPTS,
            &[retry_count.to_string().as_str()],
        );

        // Calculate next backoff with some jitter
        let jitter = fastrand::u64(0..=50); // Random 0-50ms
        *current_backoff_ms = (*current_backoff_ms * 2) // Exponential growth
            .min(MAX_BACKOFF_MS) // Don't exceed max backoff
            .saturating_add(jitter); // Add jitter safely

        warn!(
            retry_count,
            backoff_ms = current_backoff_ms,
            "Connection error, backing off before retry"
        );
        *retry_count += 1;

        tokio::time::sleep(Duration::from_millis(*current_backoff_ms)).await;
    }

    #[instrument(skip(self), level = "debug")]
    /// Initial both a historical sync and a live sync from the chain. This function will transition
    /// into a never ending live sync, so it should never return
    pub async fn try_sync(
        &mut self,
        contract_address: Address,
        deployment_block: u64,
    ) -> Result<(), ExecutionError> {
        info!("Starting historical sync");
        self.historical_sync(contract_address, deployment_block, SSV_EVENTS)
            .await?;

        self.is_synced.send_replace(true);

        info!("Starting live sync");
        self.live_sync(contract_address).await?;

        // If we reach there, there is some non-recoverable error and we should shut down
        Err(ExecutionError::SyncError(
            "Sync has unexpectedly exited".to_string(),
        ))
    }

    // Perform a historical sync on the network. This will fetch blocks from the contract deployment
    // block up until the current tip of the chain. This way, we can recreate the current state of
    // the network through event logs
    #[instrument(
        skip(self, contract_address, deployment_block, events),
        level = "debug"
    )]
    async fn historical_sync(
        &mut self,
        contract_address: Address,
        deployment_block: u64,
        events: &[&str],
    ) -> Result<(), ExecutionError> {
        // Start from the contract deployment block or the last block that has been processed
        let last_processed_block = self.event_processor.db.state().get_last_processed_block();
        let mut start_block = std::cmp::max(deployment_block, last_processed_block + 1);
        let recovery_target = self
            .event_processor
            .db
            .registry_recovery_target()
            .map_err(|error| ExecutionError::Database(error.to_string()))?;

        loop {
            match self.rpc_client.syncing().await {
                Ok(SyncStatus::None) => {
                    // Not syncing, we can proceed.
                }
                Ok(SyncStatus::Info(_)) => {
                    warn!("Waiting for EL to finish syncing");
                    tokio::time::sleep(SYNC_RECHECK_INTERVAL).await;
                    continue;
                }
                Err(e) => {
                    return Err(ExecutionError::RpcError(format!(
                        "Failed to fetch EL sync status: {e}"
                    )));
                }
            }

            let current_block = self.rpc_client.get_block_number().await.map_err(|e| {
                ExecutionError::RpcError(format!("Failed to fetch block number: {e}"))
            })?;
            metrics::set_gauge(&metrics::EXECUTION_CURRENT_BLOCK, current_block as i64);

            let pending_target = recovery_target.filter(|&target| {
                self.event_processor.db.state().get_last_processed_block() < target
            });
            let Some(end_block) = current_block
                .checked_sub(FOLLOW_DISTANCE)
                .filter(|&end| end >= start_block)
            else {
                if let Some(target) = pending_target {
                    debug!(
                        target,
                        current_block, "Waiting for EL to cover pre-reset registry cursor"
                    );
                    tokio::time::sleep(SYNC_RECHECK_INTERVAL).await;
                    continue;
                }
                break;
            };

            // A recovery must also fetch a single remaining deployment or catch-up block.
            if pending_target.is_none()
                && start_block == end_block
                && start_block - 1 != last_processed_block
            {
                info!("Synced up to the tip of the chain, breaking");
                break;
            }

            // Block timestamps increase with the block number, so one boundary gives the
            // registration rule of every block in this pass.
            let first_proof_block = self
                .registration_lookup
                .resolve(&self.block_time_sources, start_block, end_block)
                .await?;

            struct Batch {
                logs: Vec<Log>,
                end_block: u64,
            }

            // Here, we have a start..end block that we need to sync the logs from. This range gets
            // broken up into individual ranges of BATCH_SIZE where the logs are fetches from. The
            // individual ranges are further broken up into a set of batches that are sequentially
            // processes. This makes it so we don't have a ton of logs that all have to be processed
            // in one pass

            // Chunk the start and end block range into a set of ranges of size BATCH_SIZE
            // and construct a future to fetch the logs in each range
            let mut pending_batches: VecDeque<_> = (start_block..=end_block)
                .step_by(BATCH_SIZE as usize)
                .map(|start| {
                    let (start, end) = (start, min(start + BATCH_SIZE - 1, end_block));
                    let fetch = Self::fetch_logs(
                        self.rpc_client.clone(),
                        start,
                        end,
                        contract_address,
                        events,
                    );
                    async move {
                        Ok::<_, ExecutionError>(Batch {
                            logs: fetch.await?,
                            end_block: end,
                        })
                    }
                })
                .collect();

            let mut fetching_batches = FuturesOrdered::new();

            for _ in 0..FETCH_CONCURRENT {
                let Some(batch) = pending_batches.pop_front() else {
                    break;
                };
                fetching_batches.push_back(batch);
            }

            let mut fetched_batches = VecDeque::new();
            let mut running_processor = None;

            let mut batches_started = 0;

            info!(
                start_block = start_block,
                end_block = end_block,
                "Syncing all events"
            );
            loop {
                // Check if we should start processing a batch.
                let batch_to_run = if let Some(processor) = &mut running_processor {
                    // There is already a running batch processor, so let's wait until it finishes
                    // or another batch has been fetched.
                    select! {
                        Some(batch) = fetching_batches.next() => {
                            // A batch has been fetched, but a processor is running, so store the
                            // batch and do not start another batch yet.
                            fetched_batches.push_back(batch);
                            None
                        }
                        result = processor => {
                            // Processor is done, so let's unregister it.
                            running_processor = None;
                            // Help rustc with type inference.
                            let result: Result<_, _> = result;
                            result.map_err(|e| ExecutionError::SyncError(format!("Event Processor Panicked: {e}")))??;
                            // Get the next batch that was fetched (if there is any)
                            fetched_batches.pop_front()
                        }
                    }
                } else {
                    // We have no running processor - this implies that `fetched_batches` is empty,
                    // as we start a batch immediately from there after a processor finishes.
                    // So we just have to wait for a batch from `fetching_batches`.
                    let Some(batch) = fetching_batches.next().await else {
                        // No running event processor and no more batches, we are done.
                        break;
                    };
                    Some(batch)
                };

                if let Some(batch) = batch_to_run {
                    let batch = batch?;
                    batches_started += 1;
                    if batches_started % LOG_AFTER_BATCHES == 0 {
                        info!(
                            processing_block = batch.end_block,
                            "Historical sync in progress"
                        )
                    }

                    let event_processor = self.event_processor.clone();
                    running_processor =
                        Some(spawn_blocking(move || -> Result<(), ExecutionError> {
                            event_processor.process_logs_from_fork_block(
                                batch.logs,
                                false,
                                batch.end_block,
                                first_proof_block,
                            )?;

                            metrics::set_gauge(
                                &metrics::EXECUTION_HISTORICAL_SYNC_PROGRESS,
                                batch.end_block as i64,
                            );

                            Ok(())
                        }));

                    if let Some(batch_to_fetch) = pending_batches.pop_front() {
                        // Start fetching another batch. We do this here (and not after a batch has
                        // been successfully fetched) to avoid downloading batches faster than we
                        // can process them.
                        fetching_batches.push_back(batch_to_fetch);
                    }
                }
            }

            info!("Processed all events up to block {}", end_block);

            // update end block processed information
            start_block = end_block + 1;
        }
        info!("Historical sync completed");

        if self
            .event_processor
            .db
            .state()
            .get_all_operators()
            .is_empty()
        {
            warn!("No OperatorAdded events found in historical sync, there is likely a sync error");
        }

        Ok(())
    }

    // Construct a future that will fetch logs in the range from_block..to_block.
    //
    // RPC providers cap the size of a `getLogs` response, so a range that is too busy is rejected
    // rather than returned. When that happens the range is split in half and each half is fetched
    // separately, repeating down to a single block before giving up.
    pub(super) fn fetch_logs(
        rpc_client: RootProvider,
        from_block: u64,
        to_block: u64,
        deployment_address: Address,
        events: &[&str],
    ) -> impl Future<Output = Result<Vec<Log>, ExecutionError>> + Send + use<> {
        Self::fetch_logs_with_timeout_policy(
            rpc_client,
            from_block,
            to_block,
            deployment_address,
            events,
            LogRequestTimeout::Propagate,
        )
    }

    #[instrument(
        name = "fetch_logs",
        skip(rpc_client, deployment_address, events),
        level = "debug"
    )]
    pub(super) fn fetch_logs_with_timeout_policy(
        rpc_client: RootProvider,
        from_block: u64,
        to_block: u64,
        deployment_address: Address,
        events: &[&str],
        timeout_policy: LogRequestTimeout,
    ) -> impl Future<Output = Result<Vec<Log>, ExecutionError>> + Send + use<> {
        // Setup filter and rpc client
        let filter = Filter::new().address(deployment_address).events(events);

        async move {
            let mut logs = Vec::new();
            // Ranges left to fetch. Kept as a stack so that `pop` walks the ranges in ascending
            // block order, matching the order the caller expects the logs in.
            let mut pending = vec![(from_block, to_block)];

            while let Some((from, to)) = pending.pop() {
                debug!(from, to, "Fetching logs");
                let timer = metrics::start_timer_vec(
                    &metrics::EXECUTION_LOG_FETCH_TIME,
                    &[format!("{}", to - from + 1).as_str()],
                );

                let filter = filter.clone().from_block(from).to_block(to);
                match rpc_client.get_logs(&filter).await {
                    Ok(fetched) => {
                        debug!(log_count = fetched.len(), "Successfully fetched logs");
                        metrics::stop_timer(timer);
                        logs.extend(fetched);
                    }
                    Err(e) => {
                        if from == to || !timeout_policy.should_subdivide(&e) {
                            return Err(ExecutionError::RpcError(format!(
                                "Error fetching logs: {e}"
                            )));
                        }

                        info!(from, to, "Subdividing log retrieval");
                        // `from != to` guarantees at least two blocks, so both halves are
                        // non-empty and strictly smaller than the range being split.
                        let mid = from + (to - from + 1).div_ceil(2) - 1;
                        // Push the upper half first so the lower half is fetched first.
                        pending.push((mid + 1, to));
                        pending.push((from, mid));
                    }
                }
            }

            Ok(logs)
        }
    }

    /// Exit logs need the block timestamps set. Ensure every exit in a batch of logs has a block
    /// timestamp set, fetching it from the EL if needed.
    async fn set_block_timestamps(&mut self, logs: &mut [Log]) -> Result<(), ExecutionError> {
        let mut block_timestamp_cache = HashMap::new();
        for log in logs.iter_mut() {
            if log.topic0() != Some(&SSVContract::ValidatorExited::SIGNATURE_HASH)
                || log.block_timestamp.is_some()
            {
                continue;
            }

            let block_number = log.block_number.ok_or_else(|| {
                ExecutionError::InvalidEvent("Block number not available".to_string())
            })?;

            if let Some(timestamp) = block_timestamp_cache.get(&block_number) {
                log.block_timestamp = Some(*timestamp);
            } else {
                trace!(block_number, "Block timestamp not available");

                let block = match self
                    .rpc_client
                    .get_block_by_number(BlockNumberOrTag::from(block_number))
                    .await
                {
                    Ok(Some(block)) => {
                        trace!(?block, "Fetched block");
                        block
                    }
                    Ok(None) => {
                        return Err(ExecutionError::InvalidEvent("Block not found".to_string()));
                    }
                    Err(e) => {
                        return Err(ExecutionError::RpcError(format!(
                            "Failed to fetch block {e}"
                        )));
                    }
                };

                // Store timestamp in log and cache in map
                log.block_timestamp = Some(block.header.timestamp);
                block_timestamp_cache.insert(block_number, block.header.timestamp);
            }
        }
        Ok(())
    }

    // Once caught up with the chain, start live sync which will stream in live blocks from the
    // network. The events will be processed and duties will be created in response to network
    // actions
    #[instrument(skip(self, contract_address), level = "debug")]
    async fn live_sync(&mut self, contract_address: Address) -> Result<(), ExecutionError> {
        info!(?contract_address, "Starting live sync");

        metrics::set_gauge(&metrics::EXECUTION_SYNC_STATUS, 1);

        loop {
            // Try to subscribe to a block stream
            let mut stream = self
                .ws_client
                .subscribe_blocks()
                .await
                .map_err(|e| {
                    ExecutionError::WsError(format!("Failed to subscribe to block stream: {e}"))
                })?
                .into_stream();

            info!("Successfully subscribed to block stream");

            loop {
                let block_header = match next_block_or_timeout(&mut stream).await? {
                    Some(header) => header,
                    None => break,
                };

                // Guard against integer underflow when calculating relevant_block.
                if block_header.number < self.network.ssv_contract_block + FOLLOW_DISTANCE {
                    warn!(
                        block_number = block_header.number,
                        contract_block = self.network.ssv_contract_block,
                        follow_distance = FOLLOW_DISTANCE,
                        "Received block before contract deployment + follow distance, skipping"
                    );
                    continue;
                }

                let relevant_block = block_header.number - FOLLOW_DISTANCE;

                // Skip blocks already processed (e.g. due to a reorg replaying numbers).
                let last_processed_block =
                    self.event_processor.db.state().get_last_processed_block();
                if relevant_block <= last_processed_block {
                    debug!(
                        block_number = block_header.number,
                        relevant_block, "Already synced block - likely reorg"
                    );
                    continue;
                }

                debug!(
                    block_number = block_header.number,
                    relevant_block, "Processing new block"
                );

                metrics::set_gauge(
                    &metrics::EXECUTION_CURRENT_BLOCK,
                    block_header.number as i64,
                );

                let mut logs = Self::fetch_logs(
                    self.rpc_client.clone(),
                    last_processed_block + 1,
                    relevant_block,
                    contract_address,
                    SSV_EVENTS,
                )
                .await?;

                self.set_block_timestamps(&mut logs).await?;

                let log_count = logs.len();

                // Only a registration needs the rule, so other blocks make no request.
                let first_proof_block = if has_registration(&logs) {
                    self.registration_lookup
                        .resolve(
                            &self.block_time_sources,
                            last_processed_block + 1,
                            relevant_block,
                        )
                        .await?
                } else {
                    None
                };
                self.event_processor.process_logs_from_fork_block(
                    logs,
                    true,
                    relevant_block,
                    first_proof_block,
                )?;

                info!(
                    log_count,
                    "Processed contract events from block {}", relevant_block
                );
            }

            // If we get here, the stream ended (likely due to disconnect)
            error!("WebSocket stream ended, reconnecting...");
        }
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;
    use crate::util::http_with_timeout_and_fallback;

    #[tokio::test]
    async fn test_rpc_provider() {
        let urls = vec![
            SensitiveUrl::parse("https://eth.merkle.io").unwrap(),
            SensitiveUrl::parse("https://ethereum-rpc.publicnode.com").unwrap(),
        ];
        let provider = http_with_timeout_and_fallback(&urls);
        let block_number = provider.get_block_number().await;
        assert!(block_number.is_ok());
    }

    #[tokio::test]
    async fn test_rpc_provider_invalid_url() {
        let urls = vec![
            SensitiveUrl::parse("https://this-is-invalid.com").unwrap(),
            SensitiveUrl::parse("https://ethereum-rpc.publicnode.com").unwrap(),
        ];
        let provider = http_with_timeout_and_fallback(&urls);
        let block_number = provider.get_block_number().await;
        assert!(block_number.is_ok());
    }
}

#[cfg(test)]
mod live_sync_tests {
    use futures::stream;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn next_block_or_timeout_returns_ws_error_when_stream_is_idle() {
        let mut idle_stream = stream::pending::<Header>();
        let outer = STREAM_IDLE_TIMEOUT + Duration::from_secs(10);

        let result = timeout(outer, next_block_or_timeout(&mut idle_stream)).await;

        match result {
            Ok(Err(ExecutionError::WsError(msg))) => {
                assert!(
                    msg.contains(&STREAM_IDLE_TIMEOUT.as_secs().to_string()),
                    "WsError message should mention the idle timeout, got: {msg}"
                );
            }
            Ok(other) => panic!("expected Err(WsError), got {other:?}"),
            Err(_) => panic!(
                "next_block_or_timeout hung past {}s — timeout guard missing?",
                outer.as_secs()
            ),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn next_block_or_timeout_returns_header_when_stream_yields() {
        let header: Header = Header::default();
        let mut live_stream = stream::iter(vec![header]);

        let result = next_block_or_timeout(&mut live_stream).await;

        assert!(
            matches!(result, Ok(Some(_))),
            "expected Ok(Some(header)), got {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_block_or_timeout_returns_none_when_stream_ends() {
        let mut empty_stream = stream::empty::<Header>();

        let result = next_block_or_timeout(&mut empty_stream).await;

        assert!(
            matches!(result, Ok(None)),
            "expected Ok(None), got {result:?}"
        );
    }
}

#[cfg(test)]
mod log_request_tests {
    use super::*;

    #[test]
    fn existing_log_error_policy_is_preserved_for_both_callers() {
        let rpc_error = RpcError::ErrorResp(
            serde_json::from_value(
                serde_json::json!({"code": -32005, "message": "range too large"}),
            )
            .unwrap(),
        );
        let invalid_request = reqwest::Client::new()
            .get("invalid url")
            .build()
            .unwrap_err();
        for policy in [LogRequestTimeout::Propagate, LogRequestTimeout::Subdivide] {
            assert!(policy.should_subdivide(&TransportErrorKind::http_error(413, String::new())));
            assert!(policy.should_subdivide(&rpc_error));
            assert!(!policy.should_subdivide(&TransportErrorKind::custom_str("timed out")));
        }
        assert!(
            !LogRequestTimeout::Subdivide
                .should_subdivide(&TransportErrorKind::custom(invalid_request))
        );
    }
}
