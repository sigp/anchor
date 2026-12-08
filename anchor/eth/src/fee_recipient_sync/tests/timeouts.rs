use std::{future::pending, sync::Mutex, time::Duration};

use alloy::providers::ProviderBuilder;
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;

// Return deterministic headers and one optional fee event. Withhold the HTTP response
// for selected log ranges so Alloy reports the same reqwest error as a slow EL.
struct FeeRpc {
    provider: RootProvider,
    log_ranges: Arc<Mutex<Vec<(u64, u64)>>>,
    server: JoinHandle<()>,
}

impl FeeRpc {
    async fn new(end: u64, event: Option<Log>, stalled: &'static [(u64, u64)]) -> Self {
        let log_ranges = Arc::new(Mutex::new(Vec::new()));
        let recorded = log_ranges.clone();
        let handler = post(move |Json(request): Json<Value>| {
            let recorded = recorded.clone();
            let event = event.clone();
            async move {
                let params = &request["params"];
                let number = |value: &Value| {
                    u64::from_str_radix(value.as_str().unwrap().strip_prefix("0x").unwrap(), 16)
                        .unwrap()
                };
                let result = match request["method"].as_str().unwrap() {
                    "eth_blockNumber" => json!(format!("0x{:x}", end + FOLLOW_DISTANCE)),
                    "eth_getBlockByNumber" => {
                        let height = number(&params[0]);
                        json!(block(height, height * 12))
                    }
                    "eth_getLogs" => {
                        let from = number(&params[0]["fromBlock"]);
                        let to = number(&params[0]["toBlock"]);
                        recorded.lock().unwrap().push((from, to));
                        if stalled.contains(&(from, to)) {
                            pending::<()>().await;
                        }
                        let logs: Vec<_> = event
                            .into_iter()
                            .filter(|log| (from..=to).contains(&log.block_number.unwrap()))
                            .collect();
                        json!(logs)
                    }
                    method => panic!("unexpected RPC method {method}"),
                };
                Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/", handler))
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let provider = ProviderBuilder::default().connect_reqwest(client, url);
        Self {
            provider,
            log_ranges,
            server,
        }
    }

    fn ranges(&self) -> Vec<(u64, u64)> {
        self.log_ranges.lock().unwrap().clone()
    }
}

impl Drop for FeeRpc {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn checkpoint(height: u64) -> FeeRecipientCheckpoint {
    let header = block(height, height * 12).header;
    FeeRecipientCheckpoint {
        block_number: height,
        block_hash: header.hash.0,
        block_timestamp: header.timestamp,
    }
}

fn syncer(end: u64, providers: Vec<RootProvider>) -> FeeRecipientSyncer {
    let db = Arc::new(NetworkDatabase::new_in_memory(&random_rsa(), "test").unwrap());
    db.commit_fee_recipient_range(None, checkpoint(1), &[])
        .unwrap();
    set_registry_head(&db, end);
    FeeRecipientSyncer {
        providers,
        db,
        contract: Address::repeat_byte(1),
        deployment_block: 1,
    }
}

#[tokio::test]
async fn fee_timeout_splits_on_first_attempt_and_matches_fast_full_range() {
    let (log, owner, recipient) = fee_log(Address::repeat_byte(1), &block(5000, 60000));
    let slow = FeeRpc::new(10001, Some(log.clone()), &[(2, 10001)]).await;
    let fast = FeeRpc::new(10001, Some(log), &[]).await;
    for endpoint in [&slow, &fast] {
        let mut syncer = syncer(10001, vec![endpoint.provider.clone()]);
        assert!(!syncer.sync_range().await.unwrap());
        assert_eq!(
            syncer.db.fee_recipient_checkpoint().unwrap(),
            Some(checkpoint(10001))
        );
        assert_eq!(
            syncer.db.fee_recipient_at(owner, 60000).unwrap(),
            Some(recipient)
        );
    }
    assert_eq!(slow.ranges(), [(2, 10001), (2, 5001), (5002, 10001)]);
    assert_eq!(fast.ranges(), [(2, 10001)]);
}

#[tokio::test]
async fn failed_upper_singleton_preserves_checkpoint_and_restarts_on_fallback() {
    let (log, owner, _) = fee_log(Address::repeat_byte(1), &block(2, 24));
    let primary = FeeRpc::new(3, Some(log), &[(2, 3), (3, 3)]).await;
    let fallback = FeeRpc::new(3, None, &[]).await;
    let mut syncer = syncer(3, vec![primary.provider.clone()]);
    assert!(syncer.sync_range().await.is_err());
    assert_eq!(
        syncer.db.fee_recipient_checkpoint().unwrap(),
        Some(checkpoint(1))
    );
    assert_eq!(syncer.db.fee_recipient_at(owner, 24).unwrap(), None);
    assert_eq!(primary.ranges(), [(2, 3), (2, 2), (3, 3)]);

    syncer.providers.push(fallback.provider.clone());
    assert!(!syncer.sync_range().await.unwrap());
    assert_eq!(primary.ranges(), [(2, 3), (2, 2), (3, 3)].repeat(2));
    assert_eq!(fallback.ranges(), [(2, 3)]);
    assert_eq!(
        syncer.db.fee_recipient_checkpoint().unwrap(),
        Some(checkpoint(3))
    );
    assert_eq!(syncer.db.fee_recipient_at(owner, 24).unwrap(), Some(owner));
}

#[tokio::test]
async fn registry_log_timeout_propagates_without_subdivision() {
    let rpc = FeeRpc::new(3, None, &[(2, 3)]).await;
    let result = SsvEventSyncer::fetch_logs(rpc.provider.clone(), 2, 3, Address::ZERO, &[]).await;
    assert!(result.is_err());
    assert_eq!(rpc.ranges(), [(2, 3)]);
}
