use std::time::Duration;

use alloy::{
    primitives::U64,
    providers::{Provider, RootProvider},
    rpc::types::Log,
    sol_types::SolEvent,
};
use futures::{StreamExt, stream::FuturesUnordered};
use serde::Deserialize;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tracing::warn;

use crate::{error::ExecutionError, generated::SSVContract};

pub(super) const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Elapsed time to an SSV fork, bounded by Go's signed nanosecond duration.
pub fn checked_fork_offset(period: Duration, count: u64) -> Option<Duration> {
    if period.is_zero() {
        return None;
    }
    let nanos = period.as_nanos().checked_mul(u128::from(count))?;
    Some(Duration::from_nanos(i64::try_from(nanos).ok()? as u64))
}

pub(super) fn activation_time(genesis: u64, epoch_duration: Duration, epoch: u64) -> Option<u64> {
    genesis.checked_add(checked_fork_offset(epoch_duration, epoch)?.as_secs())
}

// Read only the fields needed for classification. This RPC works on standard EL endpoints,
// including ones which add fields to their header type.
#[derive(Debug, Deserialize)]
struct BlockTime {
    number: U64,
    timestamp: U64,
}

fn rpc_error(err: impl std::fmt::Display) -> ExecutionError {
    ExecutionError::RpcError(format!("Registration block time: {err}"))
}

async fn endpoint_block_time(rpc: &RootProvider, number: u64) -> Result<u64, ExecutionError> {
    let block: Option<BlockTime> = rpc
        .client()
        .request("eth_getBlockByNumber", (U64::from(number), false))
        .await
        .map_err(rpc_error)?;
    block
        .filter(|b| b.number == U64::from(number))
        .map(|b| b.timestamp.to())
        .ok_or_else(|| rpc_error(format!("missing or mismatched block {number}")))
}

// Validate each response before choosing a fallback. An endpoint returning null for pruned
// history must not hide a usable header from another endpoint.
pub(super) async fn timestamp_by_number(
    sources: &[RootProvider],
    number: u64,
) -> Result<u64, ExecutionError> {
    let mut attempts = FuturesUnordered::new();
    for rpc in sources {
        attempts.push(endpoint_block_time(rpc, number));
    }
    timeout(RPC_TIMEOUT, async {
        let mut last = rpc_error("no execution endpoints");
        while let Some(result) = attempts.next().await {
            match result {
                Ok(timestamp) => return Ok(timestamp),
                Err(error) => last = error,
            }
        }
        Err(last)
    })
    .await
    .map_err(rpc_error)?
}

// The sync loop backs off only while `eth_blockNumber` fails, so a failed lookup is retried
// here. The delays are the Go client's: 1s doubling to 15s, for 5 minutes.
async fn timestamp_with_retry(
    sources: &[RootProvider],
    number: u64,
) -> Result<u64, ExecutionError> {
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut delay = Duration::from_secs(1);
    loop {
        let error = match timeout_at(deadline, timestamp_by_number(sources, number)).await {
            Ok(Ok(timestamp)) => return Ok(timestamp),
            Ok(Err(error)) => error,
            Err(_) => rpc_error(format!("block {number} timed out")),
        };
        if Instant::now() + delay >= deadline {
            return Err(error);
        }
        // The error is not logged here. A transport error may contain an endpoint URL.
        warn!(
            block_number = number,
            retry_after_seconds = delay.as_secs(),
            "Retrying registration block timestamp lookup"
        );
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(15));
    }
}

pub(super) fn has_registration(logs: &[Log]) -> bool {
    logs.iter()
        .any(|log| log.topic0() == Some(&SSVContract::ValidatorAdded::SIGNATURE_HASH))
}

/// Finds the first execution block which uses the registration proof rule.
///
/// Block timestamps increase with the block number, and sync only reads blocks at the follow
/// distance. One boundary therefore settles every block. `before` and `from` are facts about the
/// chain, so they are kept across sync passes.
#[derive(Default)]
pub(super) struct RegistrationLookup {
    activation: Option<u64>,
    // The highest block known to be before activation.
    before: Option<u64>,
    // The lowest block known to be at or after activation.
    from: Option<u64>,
}

impl RegistrationLookup {
    pub(super) fn new(activation: Option<u64>) -> Self {
        Self {
            activation,
            ..Self::default()
        }
    }

    fn learn(&mut self, number: u64, active: bool) {
        if active {
            self.from = Some(self.from.map_or(number, |old| old.min(number)));
        } else {
            self.before = Some(self.before.map_or(number, |old| old.max(number)));
        }
    }

    // The part of `start..=end` which the known bounds do not settle.
    fn unsettled(&self, start: u64, end: u64) -> Option<(u64, u64)> {
        let low = self
            .before
            .map_or(start, |before| start.max(before.saturating_add(1)));
        let high = match self.from {
            Some(from) => end.min(from.checked_sub(1)?),
            None => end,
        };
        (low <= high).then_some((low, high))
    }

    /// Settle every block in `start..=end`. Returns the first block which uses the proof rule,
    /// if one is known. Every settled block below it uses the legacy rule.
    ///
    /// A range before the fork costs one request, for its last block. The first range which
    /// reaches the fork is searched once. After that no request is made.
    pub(super) async fn resolve(
        &mut self,
        rpc: &[RootProvider],
        start: u64,
        end: u64,
    ) -> Result<Option<u64>, ExecutionError> {
        let Some(activation) = self.activation else {
            return Ok(None);
        };
        while let Some((low, high)) = self.unsettled(start, end) {
            let probe = if self.from.is_none() {
                high
            } else {
                low + (high - low) / 2
            };
            let active = timestamp_with_retry(rpc, probe).await? >= activation;
            self.learn(probe, active);
        }
        Ok(self.from)
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        primitives::{Address, B256, LogData},
        providers::ProviderBuilder,
        transports::mock::Asserter,
    };
    use serde_json::{Value, json};

    use super::*;

    const T: u64 = 1_000;
    // The first block at or after `T`. Blocks are one second apart.
    const FORK: u64 = 64;

    fn mocked() -> (Asserter, [RootProvider; 1]) {
        let mock = Asserter::new();
        let rpc = ProviderBuilder::default().connect_mocked_client(mock.clone());
        (mock, [rpc])
    }

    fn header(mock: &Asserter, number: u64, timestamp: u64) {
        mock.push_success(&json!({
            "number":U64::from(number), "hash":B256::left_padding_from(&number.to_be_bytes()),
            "timestamp":U64::from(timestamp)
        }));
    }

    // The mock answers in push order whatever block is requested, and a header for another
    // block is rejected. The pushed order therefore pins the probe order.
    fn headers(mock: &Asserter, probes: &[u64]) {
        for &number in probes {
            header(mock, number, T - FORK + number);
        }
    }

    fn log(topic: B256) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data: LogData::new_unchecked(vec![topic], Default::default()),
            },
            ..Default::default()
        }
    }

    #[test]
    fn epoch_start_uses_beacon_genesis_and_checked_go_duration() {
        assert_eq!(
            activation_time(120, Duration::from_secs(32), 134_217_728),
            Some(4_294_967_416)
        );
        assert_eq!(
            checked_fork_offset(Duration::from_nanos(1), i64::MAX as u64),
            Some(Duration::from_nanos(i64::MAX as u64))
        );
        assert_eq!(
            checked_fork_offset(Duration::from_nanos(1), i64::MAX as u64 + 1),
            None
        );
        assert_eq!(activation_time(10, Duration::from_millis(500), 3), Some(11));
        assert_eq!(activation_time(10, Duration::from_secs(384), 0), Some(10));
        assert_eq!(activation_time(u64::MAX, Duration::from_secs(1), 1), None);
        assert_eq!(activation_time(0, Duration::from_secs(384), u64::MAX), None);
    }

    #[test]
    fn has_registration_finds_validator_added_among_other_logs() {
        let other = log(SSVContract::OperatorAdded::SIGNATURE_HASH);
        let added = log(SSVContract::ValidatorAdded::SIGNATURE_HASH);
        assert!(has_registration(&[other.clone(), added]));
        assert!(!has_registration(&[other]));
        assert!(!has_registration(&[]));
    }

    #[tokio::test]
    async fn pruned_endpoint_does_not_hide_usable_history() {
        let endpoints = || {
            let (pruned, archive) = (Asserter::new(), Asserter::new());
            let sources = [&pruned, &archive]
                .map(|mock| ProviderBuilder::default().connect_mocked_client(mock.clone()));
            (pruned, archive, sources)
        };

        let (pruned, archive, sources) = endpoints();
        pruned.push_success(&Value::Null);
        header(&archive, 2, T);
        assert_eq!(timestamp_by_number(&sources, 2).await.unwrap(), T);

        // A header for another block is not an answer.
        let (pruned, archive, sources) = endpoints();
        header(&pruned, 3, T - 1);
        header(&archive, 2, T);
        assert_eq!(timestamp_by_number(&sources, 2).await.unwrap(), T);

        let (pruned, archive, sources) = endpoints();
        pruned.push_success(&Value::Null);
        header(&archive, 3, T);
        assert!(matches!(
            timestamp_by_number(&sources, 2).await,
            Err(ExecutionError::RpcError(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn unscheduled_lookup_makes_no_request() {
        let (mock, rpc) = mocked();
        headers(&mock, &[100]);
        let mut lookup = RegistrationLookup::new(None);

        assert_eq!(lookup.resolve(&rpc, 1, 100).await.unwrap(), None);

        assert_eq!((lookup.before, lookup.from), (None, None));
        assert_eq!(mock.read_q().len(), 1);
    }

    // In the tests below the mock holds exactly the expected responses. A missing request
    // leaves one queued, and an extra request finds the queue empty and fails.
    #[tokio::test(start_paused = true)]
    async fn range_before_fork_costs_one_request() {
        let (mock, rpc) = mocked();
        let mut lookup = RegistrationLookup::new(Some(T));

        for (start, end) in [(1, 10), (11, 20)] {
            headers(&mock, &[end]);

            assert_eq!(lookup.resolve(&rpc, start, end).await.unwrap(), None);

            assert_eq!((lookup.before, lookup.from), (Some(end), None));
            assert!(mock.read_q().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn crossing_range_finds_first_active_block_then_makes_no_request() {
        let (mock, rpc) = mocked();
        let mut lookup = RegistrationLookup::new(Some(T));
        // The last block, then the midpoints. Block 64 is at `T` and block 63 a second earlier.
        headers(&mock, &[100, 50, 75, 62, 68, 65, 63, 64]);

        assert_eq!(lookup.resolve(&rpc, 1, 100).await.unwrap(), Some(FORK));

        assert_eq!((lookup.before, lookup.from), (Some(FORK - 1), Some(FORK)));
        assert!(mock.read_q().is_empty());

        // A later range is already settled.
        assert_eq!(lookup.resolve(&rpc, 101, 200).await.unwrap(), Some(FORK));
        assert_eq!((lookup.before, lookup.from), (Some(FORK - 1), Some(FORK)));
    }

    #[tokio::test(start_paused = true)]
    async fn range_after_fork_settles_from_its_start_then_makes_no_request() {
        let (mock, rpc) = mocked();
        let mut lookup = RegistrationLookup::new(Some(T));
        let start = 200;
        // A restart after the fork never sees an earlier block.
        headers(&mock, &[300, 249, 224, 211, 205, 202, 200]);

        let first = lookup.resolve(&rpc, start, 300).await.unwrap().unwrap();

        assert!(first <= start);
        assert_eq!((lookup.before, lookup.from), (None, Some(start)));
        assert!(mock.read_q().is_empty());

        assert_eq!(lookup.resolve(&rpc, 301, 400).await.unwrap(), Some(first));
        assert_eq!((lookup.before, lookup.from), (None, Some(start)));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_probe_is_retried_within_the_search() {
        let (mock, rpc) = mocked();
        let mut lookup = RegistrationLookup::new(Some(T));
        // An error, a missing block and a header for another block are each asked again.
        headers(&mock, &[100, 50]);
        mock.push_failure_msg("unavailable");
        headers(&mock, &[75]);
        mock.push_success(&Value::Null);
        headers(&mock, &[62]);
        header(&mock, 99, T);
        headers(&mock, &[68, 65, 63, 64]);
        let started = Instant::now();

        assert_eq!(lookup.resolve(&rpc, 1, 100).await.unwrap(), Some(FORK));

        assert_eq!((lookup.before, lookup.from), (Some(FORK - 1), Some(FORK)));
        assert!(mock.read_q().is_empty());
        // Each probe starts again at the one second delay.
        assert_eq!(started.elapsed().as_secs(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_retries_return_the_error_and_keep_learned_bounds() {
        let (mock, rpc) = mocked();
        let mut lookup = RegistrationLookup::new(Some(T));
        headers(&mock, &[100, 50]);
        // More failures than the retry schedule can consume.
        for _ in 0..50 {
            mock.push_failure_msg("unavailable");
        }
        let started = Instant::now();

        let result = lookup.resolve(&rpc, 1, 100).await;

        assert!(matches!(result, Err(ExecutionError::RpcError(_))));
        assert!(started.elapsed() <= Duration::from_secs(300));
        assert!(!mock.read_q().is_empty());
        assert_eq!((lookup.before, lookup.from), (Some(50), Some(100)));

        // The next pass asks only for the blocks between the bounds it kept.
        let (mock, rpc) = mocked();
        headers(&mock, &[75, 62, 68, 65, 63, 64]);

        assert_eq!(lookup.resolve(&rpc, 1, 100).await.unwrap(), Some(FORK));

        assert_eq!((lookup.before, lookup.from), (Some(FORK - 1), Some(FORK)));
        assert!(mock.read_q().is_empty());
    }
}
