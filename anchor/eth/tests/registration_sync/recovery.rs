use std::{path::Path, time::Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use database::{
    FeeRecipientChange, FeeRecipientCheckpoint, RegistryForkSchedule, UniqueIndex,
    test_utils::{FileTestFixture, TEST_NETWORK},
};
use slashing_protection::{InvalidBlock, NotSafe, Safe, SlashingDatabase};
use tokio::sync::{mpsc::UnboundedSender, oneshot};
use types::{Hash256, Slot};

use super::*;

// Two execution blocks: four operators join at deployment, then a legacy registration and a
// proof-bearing registration spend consecutive nonces at activation.
const DEPLOYMENT: u64 = 1019;
const ACTIVATION: u64 = DEPLOYMENT + 1;

struct Node {
    db: Arc<NetworkDatabase>,
    syncer: SsvEventSyncer,
    queued: UnboundedReceiver<PublicKeyBytes>,
    http: JoinHandle<()>,
    ws: JoinHandle<()>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.http.abort();
        self.ws.abort();
    }
}

type RpcFixture = (Config, JoinHandle<()>, JoinHandle<()>);

async fn serve(logs: &[Log], epoch: Option<u64>, earliest_log: u64) -> RpcFixture {
    let (chain, network) = recovery_chain(logs, epoch, DEPLOYMENT);
    start_rpc_from(chain, network, earliest_log).await
}

fn recovery_chain(
    logs: &[Log],
    epoch: Option<u64>,
    deployment: u64,
) -> (Arc<Chain>, SsvNetworkConfig) {
    let mut network = SsvNetworkConfig::constant("hoodi").unwrap().unwrap();
    network.ssv_contract = CONTRACT.parse().unwrap();
    network.ssv_contract_block = deployment;
    network.glamsterdam_epoch = epoch;
    let mut block: Block = Block::default();
    block.header.inner.number = ACTIVATION;
    block.header.inner.timestamp = FORK_TIME;
    block.header.hash = logs.last().unwrap().block_hash.unwrap();
    let chain = Arc::new(Chain {
        logs: logs.to_owned(),
        registration_block: block,
        historical_tip: ACTIVATION + FOLLOW_DISTANCE,
        chain_id: CHAIN_ID,
        ws_chain_id: CHAIN_ID,
        number_requests: AtomicUsize::new(0),
        drop_header: AtomicBool::new(false),
        header_dropped: Notify::new(),
    });
    (chain, network)
}

impl Node {
    async fn start(
        db: NetworkDatabase,
        slashing: Arc<SlashingDatabase>,
        (config, http, ws): RpcFixture,
    ) -> Self {
        let (indices, queued) = unbounded_channel();
        let (exits, _) = unbounded_channel();
        let db = Arc::new(db);
        let syncer = SsvEventSyncer::new(db.clone(), indices, exits, slashing, config)
            .await
            .unwrap();
        assert!(!*syncer.is_synced().borrow());
        Self {
            db,
            syncer,
            queued,
            http,
            ws,
        }
    }

    async fn catch_up(&mut self) {
        // This watch also gates normal client startup before it starts duties.
        let mut ready = self.syncer.is_synced();
        let sync = self.syncer.try_sync(CONTRACT.parse().unwrap(), DEPLOYMENT);
        timeout(Duration::from_secs(15), async {
            tokio::select! {
                biased;
                _ = ready.wait_for(|ready| *ready) => {},
                result = sync => panic!("sync ended before duty readiness: {result:?}"),
            }
        })
        .await
        .unwrap();
        assert_eq!(self.db.state().get_last_processed_block(), ACTIVATION);
    }
}

fn compare_registry(db: &NetworkDatabase, reference: &Path) {
    let conn = db.connection().unwrap();
    conn.execute("ATTACH DATABASE ?1 AS fresh", [reference.to_str().unwrap()])
        .unwrap();
    for table in [
        "metadata",
        "operators",
        "skipped_operator_adds",
        "owners",
        "clusters",
        "cluster_members",
        "validators",
        "shares",
    ] {
        let sql = format!(
            "SELECT NOT EXISTS (SELECT * FROM main.{table} EXCEPT SELECT * FROM fresh.{table})
             AND NOT EXISTS (SELECT * FROM fresh.{table} EXCEPT SELECT * FROM main.{table})"
        );
        assert!(
            conn.query_one(&sql, [], |row| row.get::<_, bool>(0))
                .unwrap(),
            "{table}"
        );
    }
    conn.execute_batch("DETACH DATABASE fresh").unwrap();
}

fn ordinary_registrations(operator_pem: Vec<u8>) -> (Registration, Registration, Vec<Log>) {
    let legacy = REGISTRATIONS
        .lines()
        .map(Registration::parse)
        .find(|r| r.label == "legacy_at_the_fork")
        .unwrap();
    let proof = Registration::parse(include_str!("../fixtures/next_registration.tsv").trim_end());
    let mut logs: Vec<_> = legacy
        .ids
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            let key_bytes = if i == 0 {
                Bytes::from(STANDARD.encode(&operator_pem).into_bytes())
            } else {
                common::create_valid_rsa_public_key_bytes()
            };
            common::create_operator_added_log_at_position(
                id,
                legacy.owner,
                key_bytes,
                0,
                DEPLOYMENT,
                0,
                i as u64,
            )
        })
        .collect();
    logs.push(legacy.log(false));
    let mut next = proof.log(false);
    next.log_index = Some(1);
    logs.push(next);
    for log in &mut logs {
        log.inner.address = CONTRACT.parse().unwrap();
    }

    (legacy, proof, logs)
}

/// Reopen the same registry and slashing files after interrupting recovery between two committed
/// execution blocks. Compare all registry rows against a separate, uninterrupted fresh sync.
#[tokio::test]
async fn incompatible_history_resumes_from_its_committed_block_before_duties() {
    let fixture = FileTestFixture::new_empty();
    drop(fixture.data.db);
    let key = &fixture.data.pubkey;
    let db_path = &fixture.path;
    let fresh_path = db_path.with_file_name("fresh.sqlite");
    let slashing_path = db_path.with_file_name("slashing_protection.sqlite");
    let open = |path: &Path| NetworkDatabase::new(path, key, TEST_NETWORK).unwrap();
    let (legacy, proof, logs) = ordinary_registrations(key.public_key_to_pem().unwrap());
    let old_slashing = Arc::new(SlashingDatabase::create(&slashing_path).unwrap());
    let mut old = Node::start(
        open(db_path),
        old_slashing.clone(),
        serve(&logs, None, DEPLOYMENT).await,
    )
    .await;
    old.catch_up().await;
    assert_eq!(old.queued.try_recv().unwrap(), legacy.key);
    assert!(old.queued.try_recv().is_err());
    assert!(old.db.state().shares().get_by(&legacy.key).is_some());
    let slot = Slot::new(42);
    let signed = Hash256::repeat_byte(1);
    assert_eq!(
        old_slashing.check_and_insert_block_signing_root(&legacy.key, slot, signed.into()),
        Ok(Safe::Valid)
    );
    let checkpoint = FeeRecipientCheckpoint {
        block_number: ACTIVATION,
        block_hash: legacy.hash.0,
        block_timestamp: FORK_TIME,
    };
    let recipient = Address::repeat_byte(17);
    old.db
        .commit_fee_recipient_range(
            None,
            checkpoint,
            &[FeeRecipientChange {
                owner: legacy.owner,
                recipient,
                block_number: DEPLOYMENT,
                block_timestamp: FORK_TIME - 12,
                log_index: 4,
            }],
        )
        .unwrap();
    drop(old);
    drop(old_slashing);

    let mut interrupted_logs = logs.clone();
    // The two registrations now disagree on their containing block's identity. Processing
    // stops after committing all four operators from the preceding block.
    interrupted_logs[4].block_hash = Some(B256::repeat_byte(42));
    let interrupted_rpc = serve(&interrupted_logs, Some(FORK_EPOCH), DEPLOYMENT).await;
    let resumed_rpc = serve(&logs, Some(FORK_EPOCH), ACTIVATION).await;
    let start = Instant::now();
    let mut interrupted = Node::start(
        open(db_path),
        Arc::new(SlashingDatabase::open(&slashing_path).unwrap()),
        interrupted_rpc,
    )
    .await;
    let initial_startup = start.elapsed();
    assert!(interrupted.db.state().get_own_id().is_none());
    assert!(
        interrupted
            .db
            .state()
            .shares()
            .get_by(&legacy.key)
            .is_none()
    );
    assert_eq!(
        interrupted.db.get_nonce_for_owner(legacy.owner).unwrap(),
        None
    );
    let mut ready = interrupted.syncer.is_synced();
    let first_replay_start = Instant::now();
    let error = timeout(
        Duration::from_secs(15),
        interrupted
            .syncer
            .try_sync(CONTRACT.parse().unwrap(), DEPLOYMENT),
    )
    .await
    .unwrap()
    .unwrap_err();
    let interrupted_replay = first_replay_start.elapsed();
    assert!(
        error.to_string().contains("inconsistent block hashes"),
        "{error}"
    );
    assert!(!ready.has_changed().unwrap());
    assert!(!*ready.borrow_and_update());
    assert_eq!(
        interrupted.db.registry_progress().unwrap(),
        (
            DEPLOYMENT,
            Some(RegistryForkSchedule {
                epoch: Some(FORK_EPOCH),
                covered_block: DEPLOYMENT
            })
        )
    );
    assert_eq!(interrupted.db.state().get_all_operators().len(), 4);
    assert!(interrupted.queued.try_recv().is_err());
    drop(interrupted);

    let restart = Instant::now();
    let slashing = Arc::new(SlashingDatabase::open(&slashing_path).unwrap());
    let mut recovered = Node::start(open(db_path), slashing.clone(), resumed_rpc).await;
    assert_eq!(recovered.db.state().get_last_processed_block(), DEPLOYMENT);
    let resumed_replay_start = Instant::now();
    recovered.catch_up().await;
    let ready_at = Instant::now();
    eprintln!(
        "File-backed recovery on two synthetic blocks, four operators and two registrations. \
         Initial startup including header check and reset {initial_startup:?}, \
         replay until interruption {interrupted_replay:?}, restart through readiness {:?} \
         (including {:?} replay), total first open through sync-watch readiness {:?}",
        ready_at.duration_since(restart),
        ready_at.duration_since(resumed_replay_start),
        ready_at.duration_since(start),
    );
    assert_eq!(recovered.db.state().get_own_id().unwrap().0, legacy.ids[0]);
    assert_eq!(
        recovered.db.get_nonce_for_owner(legacy.owner).unwrap(),
        Some(1)
    );
    assert!(recovered.db.state().shares().get_by(&legacy.key).is_none());
    assert!(recovered.db.state().shares().get_by(&proof.key).is_some());
    assert_eq!(recovered.queued.try_recv().unwrap(), proof.key);
    assert!(recovered.queued.try_recv().is_err());
    assert_eq!(
        recovered.db.fee_recipient_checkpoint().unwrap(),
        Some(checkpoint)
    );
    recovered.db.set_fee_recipient_checkpoint_verified(true);
    assert_eq!(
        recovered
            .db
            .fee_recipient_at(legacy.owner, FORK_TIME - 1)
            .unwrap(),
        Some(recipient)
    );
    assert_eq!(
        slashing.check_and_insert_block_signing_root(&legacy.key, slot, signed.into()),
        Ok(Safe::SameData)
    );
    assert!(matches!(
        slashing.check_and_insert_block_signing_root(
            &legacy.key,
            slot,
            Hash256::repeat_byte(2).into()
        ),
        Err(NotSafe::InvalidBlock(InvalidBlock::DoubleBlockProposal(_)))
    ));

    let fresh_slashing =
        SlashingDatabase::create(&db_path.with_file_name("fresh_slashing.sqlite")).unwrap();
    let mut fresh = Node::start(
        open(&fresh_path),
        Arc::new(fresh_slashing),
        serve(&logs, Some(FORK_EPOCH), DEPLOYMENT).await,
    )
    .await;
    fresh.catch_up().await;
    drop(fresh);
    compare_registry(&recovered.db, &fresh_path);
    drop(recovered);

    let mut restarted = Node::start(
        open(db_path),
        slashing,
        serve(&logs, Some(FORK_EPOCH), ACTIVATION + 1).await,
    )
    .await;
    assert_eq!(restarted.db.state().get_last_processed_block(), ACTIVATION);
    restarted.catch_up().await;
    assert!(restarted.queued.try_recv().is_err());
    compare_registry(&restarted.db, &fresh_path);
}

// The provider answers all historical requests normally, including the old cursor's header.
// Each eth_blockNumber request waits for a head chosen by the test.
async fn serve_controlled_head(
    logs: &[Log],
    epoch: Option<u64>,
    earliest_log: u64,
) -> (RpcFixture, UnboundedReceiver<oneshot::Sender<u64>>) {
    // Deploy one empty block before OperatorAdded so the first pass spans [1018, 1019].
    let (chain, network) = recovery_chain(logs, epoch, DEPLOYMENT - 1);
    let (requests, rx): (UnboundedSender<oneshot::Sender<u64>>, _) = unbounded_channel();
    let ordinary = (chain.clone(), earliest_log);
    let router = Router::new().route("/", post(move |Json(request): Json<Value>| {
        let requests = requests.clone();
        let ordinary = ordinary.clone();
        async move {
            if request["method"] == "eth_blockNumber" {
                let (reply, head) = oneshot::channel();
                // Closing the server during a simulated restart cancels an outstanding poll.
                let _ = requests.send(reply);
                let head = head.await.unwrap_or(ACTIVATION + FOLLOW_DISTANCE - 1);
                Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": format!("{head:#x}")}))
            } else {
                rpc(State(ordinary), Json(request)).await
            }
        }
    }));
    (serve_rpc(chain, network, router).await, rx)
}

#[tokio::test]
async fn recovery_waits_for_the_previous_cursor_across_restarts_and_schedule_changes() {
    let fixture = FileTestFixture::new_empty();
    let (legacy, proof, logs) =
        ordinary_registrations(fixture.data.pubkey.public_key_to_pem().unwrap());
    let slashing = Arc::new(
        SlashingDatabase::create(&fixture.path.with_file_name("slashing.sqlite")).unwrap(),
    );
    let mut old = Node::start(
        fixture.data.db,
        slashing.clone(),
        serve(&logs, None, DEPLOYMENT).await,
    )
    .await;
    old.catch_up().await;
    assert!(old.db.state().shares().get_by(&legacy.key).is_some());
    drop(old);

    // First start under the new schedule, restart at 1019 with that same schedule, then
    // reset again at 1019 by moving the boundary before deployment. The original 1020
    // requirement still applies after this second, shorter reset.
    for (epoch, first_log, advance) in [
        (FORK_EPOCH, DEPLOYMENT - 1, false),
        (FORK_EPOCH, ACTIVATION, false),
        (FORK_EPOCH - 1, DEPLOYMENT - 1, true),
    ] {
        let (rpc, mut heads) = serve_controlled_head(&logs, Some(epoch), first_log).await;
        let db = NetworkDatabase::new(&fixture.path, &fixture.data.pubkey, TEST_NETWORK).unwrap();
        let mut node = Node::start(db, slashing.clone(), rpc).await;
        let resumed = first_log == ACTIVATION;
        assert_eq!(
            node.db.state().get_last_processed_block(),
            if resumed { DEPLOYMENT } else { 0 }
        );
        let db = node.db.clone();
        let mut ready = node.syncer.is_synced();
        let check = async {
            // On the first and third opens, the first pass commits block 1019. A second poll
            // establishes that the available range is exhausted. On the middle open the
            // range is already exhausted at the first poll.
            for _ in 0..if resumed { 1 } else { 2 } {
                heads
                    .recv()
                    .await
                    .unwrap()
                    .send(ACTIVATION + FOLLOW_DISTANCE - 1)
                    .unwrap();
            }
            let next = tokio::select! {
                biased;
                _ = ready.wait_for(|v| *v) => panic!("duties released at cursor {} below {ACTIVATION}", db.state().get_last_processed_block()),
                next = heads.recv() => next.unwrap(),
            };
            assert_eq!(db.state().get_last_processed_block(), DEPLOYMENT);
            assert_eq!(db.state().get_all_operators().len(), 4);
            assert!(db.state().shares().get_by(&proof.key).is_none());
            assert!(!*ready.borrow());
            if advance {
                next.send(ACTIVATION + FOLLOW_DISTANCE).unwrap();
                loop {
                    tokio::select! {
                        biased;
                        _ = ready.wait_for(|v| *v) => break,
                        head = heads.recv() => head.unwrap().send(ACTIVATION + FOLLOW_DISTANCE).unwrap(),
                    }
                }
                assert_eq!(db.state().get_last_processed_block(), ACTIVATION);
                assert!(db.state().shares().get_by(&proof.key).is_some());
            }
        };
        tokio::select! {
            biased;
            result = timeout(Duration::from_secs(25), check) => result.expect("timed out waiting for registry catch-up"),
            result = node.syncer.sync() => panic!("node sync ended: {result:?}"),
        }
    }
}

#[tokio::test]
async fn pending_schedule_removal_requires_matching_execution_endpoints_on_restart() {
    let fixture = FileTestFixture::new_empty();
    let (legacy, proof, logs) =
        ordinary_registrations(fixture.data.pubkey.public_key_to_pem().unwrap());
    let slashing = Arc::new(
        SlashingDatabase::create(&fixture.path.with_file_name("slashing.sqlite")).unwrap(),
    );
    let open = || NetworkDatabase::new(&fixture.path, &fixture.data.pubkey, TEST_NETWORK).unwrap();
    let mut old = Node::start(
        fixture.data.db,
        slashing.clone(),
        serve(&logs, Some(FORK_EPOCH), DEPLOYMENT).await,
    )
    .await;
    old.catch_up().await;
    assert!(old.db.state().shares().get_by(&proof.key).is_some());
    drop(old);

    // Remove the schedule on the right chain, then stop after its first replay batch.
    // Block 1020 is still outside the follow distance of this endpoint's head (1027).
    let (rpc, mut heads) = serve_controlled_head(&logs, None, DEPLOYMENT - 1).await;
    let mut removing = Node::start(open(), slashing.clone(), rpc).await;
    let ready = removing.syncer.is_synced();
    tokio::select! {
        result = timeout(Duration::from_secs(15), async {
            heads.recv().await.unwrap().send(ACTIVATION + FOLLOW_DISTANCE - 1).unwrap();
            heads.recv().await.unwrap()
        }) => { let _outstanding_poll = result.unwrap(); },
        result = removing.syncer.sync() => panic!("sync ended before the next head poll: {result:?}"),
    }
    assert!(!*ready.borrow());
    drop(removing);

    let assert_pending = |db: &NetworkDatabase| {
        assert_eq!(
            db.registry_progress().unwrap(),
            (
                DEPLOYMENT,
                Some(RegistryForkSchedule {
                    epoch: None,
                    covered_block: DEPLOYMENT
                })
            )
        );
        assert_eq!(db.registry_recovery_target().unwrap(), Some(ACTIVATION));
        assert_eq!(db.state().get_all_operators().len(), 4);
        for key in [&legacy.key, &proof.key] {
            assert!(db.state().shares().get_by(key).is_none());
            assert!(db.get_share_pubkeys_for_validator(key).unwrap().is_empty());
        }
    };
    let endpoint = |http_id, ws_id| {
        let (mut chain, network) = recovery_chain(&logs, None, DEPLOYMENT);
        let data = Arc::get_mut(&mut chain).unwrap();
        data.chain_id = http_id;
        data.ws_chain_id = ws_id;
        // A wrong-chain HTTP server has no registrations in the replayed block. Using it
        // would advance the cursor to 1020 with the legacy validator's share missing.
        if http_id != CHAIN_ID {
            data.logs.truncate(legacy.ids.len());
        }
        start_rpc_from(chain, network, ACTIVATION)
    };

    assert_pending(&open());
    for (http_id, ws_id) in [(CHAIN_ID + 1, CHAIN_ID), (CHAIN_ID, CHAIN_ID + 1)] {
        let (config, http, ws) = endpoint(http_id, ws_id).await;
        let (indices, _queued) = unbounded_channel();
        let (exits, _) = unbounded_channel();
        let error = SsvEventSyncer::new(Arc::new(open()), indices, exits, slashing.clone(), config)
            .await
            .err()
            .expect("pending removal must reject the wrong chain before starting sync");
        assert!(
            error.to_string().contains("1337") && error.to_string().contains("1338"),
            "{error}"
        );
        http.abort();
        ws.abort();
        assert_pending(&open());
    }

    let (wrong, wrong_http, wrong_ws) = endpoint(CHAIN_ID + 1, CHAIN_ID).await;
    let (mut config, http, ws) = endpoint(CHAIN_ID, CHAIN_ID).await;
    config.http_urls.insert(0, wrong.http_urls[0].clone());
    let mut resumed = Node::start(open(), slashing.clone(), (config, http, ws)).await;
    assert_pending(&resumed.db);
    resumed.catch_up().await;
    assert!(resumed.db.state().shares().get_by(&legacy.key).is_some());
    assert_eq!(resumed.queued.try_recv().unwrap(), legacy.key);
    assert!(resumed.queued.try_recv().is_err());
    assert_eq!(resumed.db.registry_recovery_target().unwrap(), None);
    drop(resumed);
    wrong_http.abort();
    wrong_ws.abort();

    // Ordinary unscheduled startup can still run without a configured execution chain ID.
    let (mut config, http, ws) = endpoint(CHAIN_ID, CHAIN_ID).await;
    config.chain_id = 0;
    let mut complete = Node::start(open(), slashing, (config, http, ws)).await;
    complete.catch_up().await;
    assert!(complete.queued.try_recv().is_err());
}
