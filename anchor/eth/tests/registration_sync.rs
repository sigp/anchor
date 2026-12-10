//! Replay signed four-operator registrations, including a nonce-one fixture, through
//! Anchor's HTTP log retrieval and WebSocket subscription.

mod common;
#[path = "registration_sync/recovery.rs"]
mod recovery;
#[path = "registration_sync/slashing_status.rs"]
mod slashing_status;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy::{
    primitives::{Address, B256, Bytes},
    rpc::types::{Block, Log},
    sol_types::SolEvent,
};
use axum::{Json, Router, extract::State, routing::post};
use bls::PublicKeyBytes;
use database::{
    NetworkDatabase,
    test_utils::{NoOpSlashingProtection, queries},
};
use eth::{Config, SsvEventSyncer};
use futures::{SinkExt, StreamExt};
use sensitive_url::SensitiveUrl;
use serde_json::{Value, json};
use ssv_network_config::SsvNetworkConfig;
use tokio::{
    net::TcpListener,
    sync::{
        Notify,
        mpsc::{UnboundedReceiver, unbounded_channel},
    },
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

const REGISTRATIONS: &str = include_str!("fixtures/registrations.tsv");
const CHAIN_ID: u64 = 1337;
const CONTRACT: &str = "0xBFfF570853d97636b78ebf262af953308924D3D8";
const FORK_EPOCH: u64 = 20;
const FORK_TIME: u64 = 1_616_515_680;
const EPOCH_SECONDS: u64 = 384;
const FOLLOW_DISTANCE: u64 = 8;

struct Registration {
    label: &'static str,
    owner: Address,
    ids: Vec<u64>,
    key: PublicKeyBytes,
    shares: Bytes,
    number: u64,
    timestamp: u64,
    hash: B256,
    scheduled_accept: bool,
    legacy: bool,
}

impl Registration {
    fn parse(row: &'static str) -> Self {
        let fields: [&str; 6] = row.split('\t').collect::<Vec<_>>().try_into().unwrap();
        let [owner, ids, public_key, shares, timestamp, label] = fields;
        // These outcomes and block identities come from Go's fork-rule test cases.
        let (epoch, offset, scheduled_accept) = match label {
            "legacy_one_epoch_before_the_fork" => (19, 0, true),
            "pop_one_epoch_before_the_fork" => (19, 0, false),
            "legacy_one_second_before_the_fork" => (20, 255, true),
            "pop_one_second_before_the_fork" => (20, 255, false),
            "legacy_at_the_fork" => (20, 0, false),
            "pop_at_the_fork" | "pop_at_the_fork_nonce_one" => (20, 0, true),
            "legacy_well_after_the_fork" => (1020, 0, false),
            "pop_well_after_the_fork" => (1020, 0, true),
            _ => panic!("unknown capture {label}"),
        };
        let mut hash = [0; 32];
        hash[29..].copy_from_slice(&[0xb1, epoch as u8, offset]);
        Self {
            label,
            owner: owner.parse().unwrap(),
            ids: ids.split(',').map(|id| id.parse().unwrap()).collect(),
            key: PublicKeyBytes::deserialize(&hex::decode(public_key).unwrap()).unwrap(),
            shares: hex::decode(shares).unwrap().into(),
            timestamp: timestamp.parse().unwrap(),
            number: 1000 + epoch,
            hash: hash.into(),
            scheduled_accept,
            legacy: label.starts_with("legacy"),
        }
    }

    fn log(&self, timestamp_supplied: bool) -> Log {
        let mut log = common::create_validator_added_log_at_position(
            self.owner,
            self.ids.clone(),
            self.key.serialize().to_vec().into(),
            self.shares.clone(),
            self.number,
            0,
            0,
        );
        log.inner.address = CONTRACT.parse().unwrap();
        log.block_timestamp = timestamp_supplied.then_some(self.timestamp);
        log.block_hash = Some(self.hash);
        log
    }
}

struct Chain {
    logs: Vec<Log>,
    registration_block: Block,
    historical_tip: u64,
    chain_id: u64,
    ws_chain_id: u64,
    number_requests: AtomicUsize,
    // Answer the next request for the registration block's header with null.
    drop_header: AtomicBool,
    header_dropped: Notify,
}

fn rpc_number(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

async fn rpc(
    State((chain, earliest_log)): State<(Arc<Chain>, u64)>,
    Json(request): Json<Value>,
) -> Json<Value> {
    let id = &request["id"];
    let result = match request["method"].as_str().unwrap() {
        "eth_syncing" => json!(false),
        "eth_chainId" => json!(format!("{:#x}", chain.chain_id)),
        "eth_blockNumber" => json!(format!("{:#x}", chain.historical_tip)),
        // Every block has a header. Blocks are 12 seconds apart and the registration block
        // has the timestamp Go's test gave it.
        "eth_getBlockByNumber" => {
            chain.number_requests.fetch_add(1, Ordering::Relaxed);
            let registration = &chain.registration_block.header;
            let number = rpc_number(&request["params"][0]);
            if number == registration.number && chain.drop_header.swap(false, Ordering::Relaxed) {
                chain.header_dropped.notify_one();
                Value::Null
            } else {
                let offset = 12 * (number as i64 - registration.number as i64);
                let hash = if number == registration.number {
                    registration.hash
                } else {
                    B256::left_padding_from(&number.to_be_bytes())
                };
                let mut block = chain.registration_block.clone();
                block.header.inner.number = number;
                block.header.hash = hash;
                block.header.inner.timestamp =
                    registration.timestamp.checked_add_signed(offset).unwrap();
                json!(block)
            }
        }
        "eth_getLogs" => {
            let filter = &request["params"][0];
            let address = &filter["address"];
            let registry = json!(chain.logs[0].inner.address);
            assert!(
                address == &registry || address == &json!([registry]),
                "wrong registry filter {filter}"
            );
            let from = rpc_number(&filter["fromBlock"]);
            let to = rpc_number(&filter["toBlock"]);
            assert!(
                from >= earliest_log,
                "re-fetched a committed block: {filter}"
            );
            if from > chain.registration_block.header.number {
                // The client has advanced past the registration and requested the next block.
                return Json(
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"end of fixture"}}),
                );
            }
            json!(
                chain
                    .logs
                    .iter()
                    // A registration whose RPC metadata omits the number still belongs to
                    // the fixture's registration block.
                    .filter(|log| (from..=to).contains(
                        &log.block_number
                            .unwrap_or(chain.registration_block.header.number)
                    ))
                    .collect::<Vec<_>>()
            )
        }
        other => panic!("unexpected RPC method {other}"),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

async fn serve_heads(ws: TcpListener, registration_number: u64, chain_id: u64) {
    let (stream, _) = ws.accept().await.unwrap();
    let mut socket = accept_async(stream).await.unwrap();
    let request = loop {
        let Some(Ok(Message::Text(request))) = socket.next().await else {
            return;
        };
        let request: Value = serde_json::from_str(&request).unwrap();
        if request["method"] != "eth_chainId" {
            break request;
        }
        socket
            .send(Message::text(
                json!({
                    "jsonrpc":"2.0","id":request["id"],"result":format!("{chain_id:#x}")
                })
                .to_string(),
            ))
            .await
            .unwrap();
    };
    assert_eq!(request["method"], "eth_subscribe");
    assert_eq!(request["params"], json!(["newHeads"]));
    let subscription = B256::from([1; 32]);
    socket
        .send(Message::text(
            json!({"jsonrpc":"2.0","id":request["id"],"result":subscription}).to_string(),
        ))
        .await
        .unwrap();
    for number in [registration_number, registration_number + 1] {
        let mut head: Block = Block::default();
        head.header.inner.number = number + FOLLOW_DISTANCE;
        head.header.hash = B256::from([number as u8; 32]);
        socket
            .send(Message::text(
                json!({
                    "jsonrpc":"2.0","method":"eth_subscription",
                    "params":{"subscription":subscription,"result":head.header}
                })
                .to_string(),
            ))
            .await
            .unwrap();
    }
    // Keep the connection open until the client's last RPC completes.
    while socket.next().await.is_some() {}
}

async fn start_rpc(
    chain: Arc<Chain>,
    network: SsvNetworkConfig,
) -> (Config, JoinHandle<()>, JoinHandle<()>) {
    start_rpc_from(chain, network, 0).await
}

async fn start_rpc_from(
    chain: Arc<Chain>,
    network: SsvNetworkConfig,
    earliest_log: u64,
) -> (Config, JoinHandle<()>, JoinHandle<()>) {
    let router = Router::new()
        .route("/", post(rpc))
        .with_state((chain.clone(), earliest_log));
    serve_rpc(chain, network, router).await
}

async fn serve_rpc(
    chain: Arc<Chain>,
    network: SsvNetworkConfig,
    router: Router,
) -> (Config, JoinHandle<()>, JoinHandle<()>) {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        http_urls: vec![
            SensitiveUrl::parse(&format!("http://{}", http.local_addr().unwrap())).unwrap(),
        ],
        ws_url: SensitiveUrl::parse(&format!("ws://{}", ws.local_addr().unwrap())).unwrap(),
        network,
        genesis_time: FORK_TIME - FORK_EPOCH * EPOCH_SECONDS,
        epoch_duration: Duration::from_secs(EPOCH_SECONDS),
        chain_id: CHAIN_ID,
    };
    let server = tokio::spawn(async move { axum::serve(http, router).await.unwrap() });
    let heads = tokio::spawn(serve_heads(
        ws,
        chain.registration_block.header.number,
        chain.ws_chain_id,
    ));
    (config, server, heads)
}

async fn start_node_syncer(
    config: Config,
) -> (
    SsvEventSyncer,
    Arc<NetworkDatabase>,
    UnboundedReceiver<PublicKeyBytes>,
) {
    let db = Arc::new(common::InMemoryTestFixture::new_empty().data.db);
    let (indices, queued) = unbounded_channel();
    let (exits, _exits_rx) = unbounded_channel();
    let syncer = SsvEventSyncer::new(
        db.clone(),
        indices,
        exits,
        Arc::new(NoOpSlashingProtection::new()),
        config,
    )
    .await
    .unwrap();

    (syncer, db, queued)
}

#[expect(clippy::too_many_arguments)]
async fn check_registration(
    registration: &Registration,
    operators: &[Log],
    previous: Option<&Registration>,
    registry: Address,
    live: bool,
    scheduled: bool,
    timestamp_supplied: bool,
    drop_header: bool,
) {
    let mut network = SsvNetworkConfig::constant("hoodi").unwrap().unwrap();
    network.ssv_contract = registry;
    network.ssv_contract_block = 1;
    network.glamsterdam_epoch = scheduled.then_some(FORK_EPOCH);
    let mut logs = operators.to_owned();
    if let Some(previous) = previous {
        logs.push(previous.log(timestamp_supplied));
    }
    let mut log = registration.log(timestamp_supplied);
    log.log_index = Some(u64::from(previous.is_some()));
    logs.push(log);
    for log in &mut logs {
        log.inner.address = registry;
    }
    let mut block: Block = Block::default();
    block.header.hash = registration.hash;
    block.header.inner.number = registration.number;
    block.header.inner.timestamp = registration.timestamp;
    let chain = Arc::new(Chain {
        logs,
        registration_block: block,
        historical_tip: registration.number + FOLLOW_DISTANCE - u64::from(live),
        chain_id: CHAIN_ID,
        ws_chain_id: CHAIN_ID,
        number_requests: AtomicUsize::new(0),
        drop_header: AtomicBool::new(drop_header),
        header_dropped: Notify::new(),
    });
    let (config, server, heads) = start_rpc(chain.clone(), network).await;
    let (mut syncer, db, mut queued) = start_node_syncer(config).await;

    let err = timeout(Duration::from_secs(15), async {
        let sync = syncer.try_sync(registry, 1);
        tokio::pin!(sync);
        if drop_header {
            // The lookup retries after a second. Until then the registration is not processed.
            tokio::select! {
                _ = chain.header_dropped.notified() => {},
                outcome = &mut sync => panic!("sync ended before its header lookup: {outcome:?}"),
            }
            assert!(db.state().get_last_processed_block() < registration.number);
            assert_eq!(db.get_nonce_for_owner(registration.owner).unwrap(), None);
            assert!(queued.try_recv().is_err());
        }
        sync.await
    })
    .await
    .expect("sync must reach the end of the fixture")
    .unwrap_err();
    assert!(err.to_string().contains("end of fixture"), "{err}");
    heads.abort();
    server.abort();

    let accepted = if scheduled {
        registration.scheduled_accept
            && (registration.legacy || registry == CONTRACT.parse::<Address>().unwrap())
    } else {
        registration.legacy
    };
    let case = format!(
        "{} live={live} scheduled={scheduled} log_timestamp={timestamp_supplied} \
         drop_header={drop_header}",
        registration.label
    );
    // Only a scheduled fork needs block times, and it reads them by number.
    let header_requests = chain.number_requests.load(Ordering::Relaxed);
    assert_eq!(header_requests > 0, scheduled, "{case}");
    assert!(!chain.drop_header.load(Ordering::Relaxed), "{case}");
    assert_eq!(
        db.state().get_last_processed_block(),
        registration.number,
        "{case}"
    );
    // Anchor stores the last consumed nonce.
    assert_eq!(
        db.get_nonce_for_owner(registration.owner).unwrap(),
        Some(u64::from(previous.is_some())),
        "{case}"
    );
    assert_eq!(
        queued.try_recv().ok(),
        accepted.then_some(registration.key),
        "{case}"
    );
    assert!(queued.try_recv().is_err(), "{case}");
    let mut conn = db.connection().unwrap();
    let tx = conn.transaction().unwrap();
    assert_eq!(
        db.get_validator_metadata_tx(&registration.key, &tx)
            .unwrap()
            .is_some(),
        accepted,
        "{case}"
    );
    if let Some(previous) = previous {
        assert!(
            db.get_validator_metadata_tx(&previous.key, &tx)
                .unwrap()
                .is_none(),
            "{case}"
        );
        assert!(queries::get_shares(&previous.key, &tx).is_none(), "{case}");
    }
    let shares = queries::get_shares(&registration.key, &tx).unwrap_or_default();
    assert_eq!(
        shares.len(),
        if accepted { registration.ids.len() } else { 0 },
        "{case}"
    );
    for share in shares {
        let i = registration
            .ids
            .iter()
            .position(|id| *id == *share.operator_id)
            .unwrap();
        let key_start = 96 + i * 48;
        let ciphertext_start = 96 + registration.ids.len() * 48 + i * 256;
        assert_eq!(
            &share.share_pubkey.serialize()[..],
            &registration.shares[key_start..key_start + 48],
            "{case}"
        );
        assert_eq!(
            &share.encrypted_private_key[..],
            &registration.shares[ciphertext_start..ciphertext_start + 256],
            "{case}"
        );
    }
}

#[tokio::test]
async fn test_registration_fork_matches_go_through_live_sync_and_fresh_replay() {
    // Every matrix entry starts from its own nonce-zero registry.
    let registrations: Vec<_> = REGISTRATIONS.lines().map(Registration::parse).collect();
    let operator_logs: Vec<_> = registrations[0]
        .ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let mut log = common::create_operator_added_log_at_position(
                *id,
                registrations[0].owner,
                common::create_valid_rsa_public_key_bytes(),
                1000,
                1,
                0,
                i as u64,
            );
            log.inner.address = CONTRACT.parse().unwrap();
            log
        })
        .collect();

    let registry = CONTRACT.parse().unwrap();
    let previous = registrations
        .iter()
        .find(|r| r.label == "legacy_at_the_fork")
        .unwrap();
    let following = Registration::parse(include_str!("fixtures/next_registration.tsv").trim_end());
    for live in [false, true] {
        check_registration(
            &following,
            &operator_logs,
            Some(previous),
            registry,
            live,
            true,
            true,
            false,
        )
        .await;
    }

    for registration in &registrations {
        for live in [false, true] {
            for scheduled in [false, true] {
                // The verdict comes from block headers, so the exact-boundary milestone is
                // also replayed with logs which omit time. Unscheduled sync must accept logs
                // without a timestamp.
                let supplied = scheduled;
                check_registration(
                    registration,
                    &operator_logs,
                    None,
                    registry,
                    live,
                    scheduled,
                    supplied,
                    false,
                )
                .await;
                if scheduled && registration.label == "pop_at_the_fork" {
                    check_registration(
                        registration,
                        &operator_logs,
                        None,
                        registry,
                        live,
                        scheduled,
                        false,
                        false,
                    )
                    .await;
                    // The registration block's header is unavailable at first. Each run
                    // waits a second of real time for the retry.
                    check_registration(
                        registration,
                        &operator_logs,
                        None,
                        registry,
                        live,
                        scheduled,
                        supplied,
                        true,
                    )
                    .await;
                }
            }
        }
    }
    // The second registry on the same chain receives an ordinary proof signed for the first.
    let original = registrations
        .iter()
        .find(|r| r.label == "pop_at_the_fork")
        .unwrap();
    check_registration(
        original,
        &operator_logs,
        None,
        Address::from([0x42; 20]),
        false,
        true,
        true,
        false,
    )
    .await;
}

#[tokio::test]
async fn registration_block_identity_is_checked_before_live_or_historical_changes() {
    const BLOCK: u64 = 2;
    let registry = CONTRACT.parse().unwrap();
    let owner = Address::repeat_byte(1);
    let canonical_hash = B256::with_last_byte(2);
    let hash = Some(canonical_hash);
    let scheduled = Some(FORK_EPOCH);
    let numbered = Some(BLOCK);
    let operator = common::create_operator_added_log_at_position(
        1,
        owner,
        common::create_valid_rsa_public_key_bytes(),
        0,
        BLOCK - 1,
        0,
        0,
    );
    let removed = common::create_operator_removed_log_at_position(1, BLOCK, 0, 0);
    // Empty keys and shares can never create a validator. These markers only exercise EL
    // metadata and the nonce effect of a decoded registration.
    let marker = common::create_validator_added_log_at_position(
        owner,
        vec![],
        Bytes::new(),
        Bytes::new(),
        BLOCK,
        0,
        1,
    );

    for live in [false, true] {
        for (epoch, first, second, number, error) in [
            (scheduled, hash, hash, numbered, None),
            (scheduled, None, hash, numbered, Some("block hash")),
            (
                scheduled,
                hash,
                Some(B256::ZERO),
                numbered,
                Some("block hash"),
            ),
            (
                scheduled,
                hash,
                Some(B256::with_last_byte(3)),
                numbered,
                Some("inconsistent"),
            ),
            (scheduled, hash, hash, None, Some("block number")),
            (
                Some(FORK_EPOCH + 1),
                hash,
                None,
                numbered,
                Some("block hash"),
            ),
            (None, None, None, numbered, None),
        ] {
            let mut network = SsvNetworkConfig::constant("hoodi").unwrap().unwrap();
            network.ssv_contract = registry;
            network.ssv_contract_block = 1;
            network.glamsterdam_epoch = epoch;
            let mut logs = vec![
                operator.clone(),
                removed.clone(),
                marker.clone(),
                marker.clone(),
            ];
            for log in &mut logs {
                log.inner.address = registry;
            }
            logs[1].block_hash = hash;
            logs[2].block_hash = first;
            logs[3].block_hash = second;
            logs[3].block_number = number;
            logs[3].log_index = Some(2);

            let mut block: Block = Block::default();
            block.header.inner.number = BLOCK;
            block.header.inner.timestamp = FORK_TIME;
            block.header.hash = canonical_hash;
            let chain = Arc::new(Chain {
                logs,
                registration_block: block,
                historical_tip: BLOCK + FOLLOW_DISTANCE - u64::from(live),
                chain_id: CHAIN_ID,
                ws_chain_id: CHAIN_ID,
                number_requests: AtomicUsize::new(0),
                drop_header: AtomicBool::new(false),
                header_dropped: Notify::new(),
            });
            let (config, http, ws) = start_rpc(chain, network).await;
            let (mut syncer, db, mut queued) = start_node_syncer(config).await;

            let result = timeout(Duration::from_secs(15), syncer.try_sync(registry, 1))
                .await
                .unwrap()
                .unwrap_err();
            http.abort();
            ws.abort();

            let committed = error.is_none();
            // History fetches [1, 2] together. An unnumbered registration could belong to
            // either block, so even the operator addition must wait for a retry. Live sync
            // has already committed block 1 in an earlier fetch.
            let expected_cursor = if committed {
                BLOCK
            } else if number.is_none() && !live {
                0
            } else {
                BLOCK - 1
            };
            let detail = format!(
                "live={live}, epoch={epoch:?}, first={first:?}, second={second:?}, number={number:?}"
            );
            assert!(
                result
                    .to_string()
                    .contains(error.unwrap_or("end of fixture")),
                "{detail}: {result}"
            );
            let (cursor, schedule) = db.registry_progress().unwrap();
            assert_eq!(cursor, expected_cursor, "{detail}");
            assert_eq!(schedule.unwrap().covered_block, expected_cursor, "{detail}");
            assert_eq!(
                db.state().get_last_processed_block(),
                expected_cursor,
                "{detail}"
            );
            assert_eq!(
                db.state().get_all_operators().len(),
                usize::from(expected_cursor == BLOCK - 1),
                "{detail}"
            );
            assert_eq!(
                db.get_nonce_for_owner(owner).unwrap(),
                committed.then_some(1),
                "{detail}"
            );
            assert!(queued.try_recv().is_err(), "{detail}");
        }
    }
}

#[tokio::test]
async fn test_scheduled_startup_rejects_the_wrong_execution_chain() {
    use database::{
        PendingStateUpdates,
        test_utils::{FileTestFixture, TEST_NETWORK, assertions},
    };

    for (http_chain_id, ws_chain_id) in [(CHAIN_ID + 1, CHAIN_ID), (CHAIN_ID, CHAIN_ID + 1)] {
        for removing_schedule in [false, true] {
            let mut network = SsvNetworkConfig::constant("hoodi").unwrap().unwrap();
            network.glamsterdam_epoch = (!removing_schedule).then_some(FORK_EPOCH);
            network.ssv_contract_block = 1;
            let mut block: Block = Block::default();
            block.header.inner.number = 20;
            block.header.inner.timestamp = FORK_TIME;
            let chain = Arc::new(Chain {
                logs: vec![],
                registration_block: block,
                historical_tip: 20 + FOLLOW_DISTANCE,
                chain_id: http_chain_id,
                ws_chain_id,
                number_requests: AtomicUsize::new(0),
                drop_header: AtomicBool::new(false),
                header_dropped: Notify::new(),
            });
            let (config, http, ws) = start_rpc(chain.clone(), network).await;
            let fixture = if removing_schedule {
                FileTestFixture::new()
            } else {
                FileTestFixture::new_empty()
            };
            let db = Arc::new(fixture.data.db);
            if removing_schedule {
                let mut conn = db.connection().unwrap();
                let tx = conn.transaction().unwrap();
                let mut pending = PendingStateUpdates::default();
                db.processed_block_tx(20, Some(FORK_EPOCH), &tx, &mut pending)
                    .unwrap();
                tx.commit().unwrap();
                db.publish_pending_state_updates(pending);
            }
            let before = db.registry_progress().unwrap();
            let (indices, _indices_rx) = unbounded_channel();
            let (exits, _exits_rx) = unbounded_channel();

            let error = SsvEventSyncer::new(
                db.clone(),
                indices,
                exits,
                Arc::new(NoOpSlashingProtection::new()),
                config,
            )
            .await
            .err()
            .expect("chain mismatch must stop startup");

            assert!(
                error.to_string().contains("1337") && error.to_string().contains("1338"),
                "{error}"
            );
            assert_eq!(chain.number_requests.load(Ordering::Relaxed), 0);
            drop(db);
            let reopened = NetworkDatabase::new(&fixture.path, &fixture.data.pubkey, TEST_NETWORK)
                .expect("reopen registry after chain mismatch");
            assert_eq!(reopened.registry_progress().unwrap(), before);
            assert_eq!(reopened.state().get_last_processed_block(), before.0);
            if removing_schedule {
                assertions::validator::exists_in_memory(&reopened, &fixture.data.validator);
                assert_eq!(
                    reopened
                        .get_share_pubkeys_for_validator(&fixture.data.validator.public_key)
                        .unwrap()
                        .len(),
                    fixture.data.shares.len()
                );
            }
            http.abort();
            ws.abort();
        }
    }
}

#[tokio::test]
async fn test_scheduled_startup_uses_the_matching_http_fallback() {
    use database::PendingStateUpdates;
    use eth::generated::SSVContract::FeeRecipientAddressUpdated;

    let registry = CONTRACT.parse().unwrap();
    let owner = Address::repeat_byte(1);
    let expected_fee = Address::repeat_byte(2);
    let mut network = SsvNetworkConfig::constant("hoodi").unwrap().unwrap();
    network.glamsterdam_epoch = Some(FORK_EPOCH);
    network.ssv_contract = registry;
    network.ssv_contract_block = 1;
    let endpoint = |chain_id: u64, fee| {
        let mut end: Block = Block::default();
        end.header.inner.number = 2;
        end.header.inner.timestamp = 24;
        end.header.hash = B256::left_padding_from(&chain_id.to_be_bytes());
        let event = FeeRecipientAddressUpdated {
            owner,
            recipientAddress: fee,
        };
        let log = Log {
            inner: alloy::primitives::Log {
                address: registry,
                data: event.encode_log_data(),
            },
            block_hash: Some(B256::left_padding_from(&1u64.to_be_bytes())),
            block_number: Some(1),
            log_index: Some(0),
            ..Default::default()
        };
        Arc::new(Chain {
            logs: vec![log],
            registration_block: end,
            historical_tip: 2 + FOLLOW_DISTANCE,
            chain_id,
            ws_chain_id: CHAIN_ID,
            number_requests: AtomicUsize::new(0),
            drop_header: AtomicBool::new(false),
            header_dropped: Notify::new(),
        })
    };
    let wrong = endpoint(CHAIN_ID + 1, Address::repeat_byte(3));
    let matching = endpoint(CHAIN_ID, expected_fee);
    let (other, other_http, other_ws) = start_rpc(wrong.clone(), network.clone()).await;
    let (mut config, http, ws) = start_rpc(matching.clone(), network).await;
    config.http_urls.insert(0, other.http_urls[0].clone());
    let http_urls = config.http_urls.clone();
    let (syncer, db, _queued) = start_node_syncer(config).await;
    assert_eq!(db.state().get_last_processed_block(), 0);
    {
        let mut conn = db.connection().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingStateUpdates::default();
        db.processed_block_tx(2, Some(FORK_EPOCH), &tx, &mut pending)
            .unwrap();
        tx.commit().unwrap();
        db.publish_pending_state_updates(pending);
    }

    let fee_sync = tokio::spawn(syncer.sync_fee_recipients(&http_urls));
    let recipient = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(fee) = db.fee_recipient_at(owner, 12).unwrap() {
                break fee;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the matching endpoint should advance fee history");
    fee_sync.abort();
    assert_eq!(recipient, expected_fee);
    assert_eq!(
        db.fee_recipient_checkpoint().unwrap().unwrap().block_hash,
        matching.registration_block.header.hash.0
    );
    assert_eq!(wrong.number_requests.load(Ordering::Relaxed), 0);
    for task in [http, ws, other_http, other_ws] {
        task.abort();
    }
}
