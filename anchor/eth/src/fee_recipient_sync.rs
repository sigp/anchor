use std::{collections::HashMap, sync::Arc};

use alloy::{
    eips::BlockNumberOrTag,
    primitives::Address,
    providers::{Provider, RootProvider},
    rpc::types::Log,
    sol_types::SolEvent,
};
use database::{DatabaseError, FeeRecipientChange, FeeRecipientCheckpoint, NetworkDatabase};
use tokio::{task::spawn_blocking, time::sleep};
use tracing::{debug, warn};

use crate::{
    error::ExecutionError,
    event_parser::EventDecoder,
    generated::SSVContract::FeeRecipientAddressUpdated,
    sync::{BATCH_SIZE, FOLLOW_DISTANCE, LogRequestTimeout, SYNC_RECHECK_INTERVAL, SsvEventSyncer},
};

/// Why a pass over the execution endpoints did not sync.
#[derive(Debug)]
enum Stall {
    /// The endpoint's safe head is one block short of the registry. The registry follows
    /// WebSocket headers and this syncer polls over HTTP, so a poll can land between the two.
    OneBlockShort,
    Failed(ExecutionError),
}

impl From<ExecutionError> for Stall {
    fn from(error: ExecutionError) -> Self {
        Self::Failed(error)
    }
}

pub(super) struct FeeRecipientSyncer {
    pub providers: Vec<RootProvider>,
    pub db: Arc<NetworkDatabase>,
    pub contract: Address,
    pub deployment_block: u64,
}

impl FeeRecipientSyncer {
    pub(super) async fn run(mut self) {
        loop {
            match self.sync_range().await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(Stall::OneBlockShort) => {
                    debug!("Fee recipient endpoint is one block behind the registry, retrying")
                }
                Err(Stall::Failed(error)) => {
                    warn!(%error, "Fee recipient history sync failed, retrying")
                }
            }
            sleep(SYNC_RECHECK_INTERVAL).await;
        }
    }

    async fn sync_range(&mut self) -> Result<bool, Stall> {
        let mut last_error = None;
        let mut one_block_short = false;
        for _ in 0..self.providers.len() {
            match self.sync_range_from(&self.providers[0]).await {
                Ok(progress) => return Ok(progress),
                Err(Stall::OneBlockShort) => one_block_short = true,
                Err(Stall::Failed(error)) => last_error = Some(error),
            }
            self.providers.rotate_left(1);
        }
        // A failed endpoint is reported even if another one was only a block short.
        Err(match last_error {
            Some(error) => Stall::Failed(error),
            None if one_block_short => Stall::OneBlockShort,
            None => Stall::Failed(ExecutionError::SyncError(
                "No execution endpoints for fee recipient history".into(),
            )),
        })
    }

    async fn sync_range_from(&self, provider: &RootProvider) -> Result<bool, Stall> {
        let previous = self
            .database(NetworkDatabase::fee_recipient_checkpoint)
            .await?;
        let head = match provider.get_block_number().await {
            Ok(head) => head,
            Err(error) => {
                self.db.set_fee_recipient_checkpoint_verified(false);
                return Err(ExecutionError::RpcError(format!(
                    "Fee recipient history head: {error}"
                ))
                .into());
            }
        };
        let safe_head = head.checked_sub(FOLLOW_DISTANCE);
        if let Some(checkpoint) = previous {
            if safe_head.is_none_or(|head| head < checkpoint.block_number) {
                self.db.set_fee_recipient_checkpoint_verified(false);
                return Err(ExecutionError::SyncError(format!(
                    "Fee recipient checkpoint {} is too close to execution head {head}",
                    checkpoint.block_number
                ))
                .into());
            }
            if self
                .rebuild_if_checkpoint_changed(provider, checkpoint)
                .await?
            {
                return Ok(true);
            }
            self.db.set_fee_recipient_checkpoint_verified(true);
        }

        let from = previous.map_or(self.deployment_block, |checkpoint| {
            checkpoint.block_number + 1
        });
        let registry_head = self.db.state().get_last_processed_block();
        if from > registry_head {
            return Ok(false);
        }
        let Some(target) = safe_head.filter(|head| *head >= from) else {
            // With a checkpoint the safe head is always `from - 1` here, so only the registry
            // head shows whether the endpoint is one block behind or further.
            let one_block_short = safe_head.is_some_and(|safe| safe + 1 == from);
            return Err(if one_block_short && registry_head == from {
                Stall::OneBlockShort
            } else {
                Stall::Failed(ExecutionError::SyncError(format!(
                    "Fee recipient endpoint cannot index block {from} at execution head {head} \
                     with registry head {registry_head}"
                )))
            });
        };
        let target = target.min(registry_head);
        let to = target.min(from.saturating_add(BATCH_SIZE - 1));
        let end = block_at(provider, to).await?;
        let logs = SsvEventSyncer::fetch_logs_with_timeout_policy(
            provider.clone(),
            from,
            to,
            self.contract,
            &[FeeRecipientAddressUpdated::SIGNATURE],
            LogRequestTimeout::Subdivide,
        )
        .await?;
        let mut blocks = HashMap::from([(to, end)]);
        let mut changes = Vec::with_capacity(logs.len());
        for log in logs {
            let (number, index) = log_position(&log, from, to)?;
            let block = match blocks.get(&number) {
                Some(block) => *block,
                None => {
                    let block = block_at(provider, number).await?;
                    blocks.insert(number, block);
                    block
                }
            };
            if log.block_hash.map(|hash| hash.0) != Some(block.block_hash) {
                return Err(ExecutionError::InvalidEvent(format!(
                    "Fee recipient log does not match execution block {number}"
                ))
                .into());
            }
            let event = FeeRecipientAddressUpdated::decode_from_log(&log)?;
            changes.push(FeeRecipientChange {
                block_number: number,
                log_index: index,
                block_timestamp: block.block_timestamp,
                owner: event.owner,
                recipient: event.recipientAddress,
            });
        }

        // Detect a chain change during the log fetch, including an empty range.
        if block_at(provider, to).await? != end {
            self.db.set_fee_recipient_checkpoint_verified(false);
            return Err(ExecutionError::SyncError(format!(
                "Execution block {to} changed while fetching fee events"
            ))
            .into());
        }
        if let Some(checkpoint) = previous
            && self
                .rebuild_if_checkpoint_changed(provider, checkpoint)
                .await?
        {
            return Ok(true);
        }
        self.database(move |db| db.commit_fee_recipient_range(previous, end, &changes))
            .await?;
        debug!(
            from,
            to,
            block_timestamp = end.block_timestamp,
            "Indexed fee recipient events"
        );
        Ok(to < registry_head)
    }

    async fn rebuild_if_checkpoint_changed(
        &self,
        provider: &RootProvider,
        checkpoint: FeeRecipientCheckpoint,
    ) -> Result<bool, ExecutionError> {
        let observed = block_at(provider, checkpoint.block_number).await;
        match observed {
            Ok(observed) if observed == checkpoint => return Ok(false),
            Err(error) => {
                self.db.set_fee_recipient_checkpoint_verified(false);
                return Err(error);
            }
            Ok(_) => self.db.set_fee_recipient_checkpoint_verified(false),
        }
        warn!(
            block = checkpoint.block_number,
            "Fee recipient checkpoint changed, rebuilding history"
        );
        self.database(NetworkDatabase::reset_fee_recipient_history)
            .await?;
        Ok(true)
    }

    async fn database<T: Send + 'static>(
        &self,
        action: impl FnOnce(&NetworkDatabase) -> Result<T, DatabaseError> + Send + 'static,
    ) -> Result<T, ExecutionError> {
        let db = self.db.clone();
        spawn_blocking(move || action(&db))
            .await
            .map_err(|error| ExecutionError::Database(error.to_string()))?
            .map_err(|error| ExecutionError::Database(error.to_string()))
    }
}

async fn block_at(
    provider: &RootProvider,
    number: u64,
) -> Result<FeeRecipientCheckpoint, ExecutionError> {
    let block = provider
        .get_block_by_number(BlockNumberOrTag::from(number))
        .await
        .map_err(|error| {
            ExecutionError::RpcError(format!("Fee recipient block {number}: {error}"))
        })?
        .filter(|block| {
            block.header.number == number && (number == 0 || block.header.timestamp != 0)
        })
        .ok_or_else(|| {
            ExecutionError::RpcError(format!("Fee recipient block {number} unavailable"))
        })?;
    Ok(FeeRecipientCheckpoint {
        block_number: number,
        block_hash: block.header.hash.0,
        block_timestamp: block.header.timestamp,
    })
}

fn log_position(log: &Log, from: u64, to: u64) -> Result<(u64, u64), ExecutionError> {
    match (log.block_number, log.log_index) {
        (Some(number), Some(index)) if !log.removed && (from..=to).contains(&number) => {
            Ok((number, index))
        }
        _ => Err(ExecutionError::InvalidEvent(
            "Fee recipient log has invalid block number or log index".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    mod timeouts;

    use alloy::{
        primitives::B256,
        rpc::{client::RpcClient, types::Block},
        transports::mock::Asserter,
    };
    use database::{PendingStateUpdates, test_utils::generators::pubkey::random_rsa};

    use super::*;

    fn block(number: u64, timestamp: u64) -> Block {
        let mut block: Block = Block::default();
        block.header.hash = B256::repeat_byte(number as u8);
        block.header.inner.number = number;
        block.header.inner.timestamp = timestamp;
        block
    }

    fn push_head(asserter: &Asserter, number: u64) {
        asserter.push_success(&format!("0x{number:x}"));
    }

    fn set_registry_head(db: &NetworkDatabase, number: u64) {
        let mut conn = db.connection().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingStateUpdates::default();
        db.processed_block_tx(number, None, &tx, &mut pending)
            .unwrap();
        tx.commit().unwrap();
        drop(conn);
        db.publish_pending_state_updates(pending);
    }

    fn fee_log(contract: Address, block: &Block) -> (Log, Address, Address) {
        let owner = Address::repeat_byte(4);
        let recipient = Address::repeat_byte(5);
        let event = FeeRecipientAddressUpdated {
            owner,
            recipientAddress: recipient,
        };
        let log = Log {
            inner: alloy::primitives::Log {
                address: contract,
                data: event.encode_log_data(),
            },
            block_hash: Some(block.header.hash),
            block_number: Some(block.header.number),
            log_index: Some(3),
            ..Log::default()
        };
        (log, owner, recipient)
    }

    #[tokio::test]
    async fn fee_sync_reads_missing_log_timestamp_then_commits_an_empty_range() {
        let asserter = Asserter::new();
        let db = Arc::new(NetworkDatabase::new_in_memory(&random_rsa(), "test").unwrap());
        let mut syncer = FeeRecipientSyncer {
            providers: vec![RootProvider::new(RpcClient::mocked(asserter.clone()))],
            db: db.clone(),
            contract: Address::repeat_byte(1),
            deployment_block: 1,
        };
        let cutoff = block(1, 12);
        let later = block(2, 24);
        let (log, owner, recipient) = fee_log(syncer.contract, &cutoff);
        assert_eq!(log.block_timestamp, None);
        set_registry_head(&db, 1);
        push_head(&asserter, 1 + FOLLOW_DISTANCE);
        asserter.push_success(&cutoff);
        asserter.push_success(&vec![log]);
        asserter.push_success(&cutoff);
        assert!(!syncer.sync_range().await.unwrap());
        assert_eq!(db.fee_recipient_at(owner, 12).unwrap(), None);

        set_registry_head(&db, 2);
        push_head(&asserter, 2 + FOLLOW_DISTANCE);
        asserter.push_success(&cutoff);
        asserter.push_success(&later);
        asserter.push_success(&Vec::<Log>::new());
        asserter.push_success(&later);
        asserter.push_success(&cutoff);
        assert!(!syncer.sync_range().await.unwrap());
        assert_eq!(db.fee_recipient_at(owner, 12).unwrap(), Some(recipient));

        let checkpoint = db.fee_recipient_checkpoint().unwrap();
        // A lagging endpoint cannot revalidate or advance coverage using the registry's height.
        push_head(&asserter, 1 + FOLLOW_DISTANCE);
        assert!(syncer.sync_range().await.is_err());
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), checkpoint);
        assert_eq!(db.fee_recipient_at(owner, 12).unwrap(), None);
        push_head(&asserter, 2 + FOLLOW_DISTANCE);
        asserter.push_success(&later);
        assert!(!syncer.sync_range().await.unwrap());
        assert_eq!(db.fee_recipient_at(owner, 12).unwrap(), Some(recipient));

        // A height with missing data also withholds signing without erasing the saved history.
        push_head(&asserter, 2 + FOLLOW_DISTANCE);
        asserter.push_success(&Option::<Block>::None);
        assert!(syncer.sync_range().await.is_err());
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), checkpoint);
        assert_eq!(db.fee_recipient_at(owner, 12).unwrap(), None);
        push_head(&asserter, 2 + FOLLOW_DISTANCE);
        asserter.push_success(&later);
        assert!(!syncer.sync_range().await.unwrap());
        assert_eq!(db.fee_recipient_at(owner, 12).unwrap(), Some(recipient));

        let mut reorg = later;
        reorg.header.hash = B256::repeat_byte(0xab);
        push_head(&asserter, 2 + FOLLOW_DISTANCE);
        asserter.push_success(&reorg);
        assert!(syncer.sync_range().await.unwrap());
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), None);
        assert_eq!(db.fee_recipient_at(owner, 12).unwrap(), None);
    }

    #[tokio::test]
    async fn fee_sync_does_not_advance_coverage_if_event_header_is_unavailable() {
        let asserter = Asserter::new();
        let db = Arc::new(NetworkDatabase::new_in_memory(&random_rsa(), "test").unwrap());
        let mut syncer = FeeRecipientSyncer {
            providers: vec![RootProvider::new(RpcClient::mocked(asserter.clone()))],
            db: db.clone(),
            contract: Address::repeat_byte(1),
            deployment_block: 1,
        };
        let initial = block(1, 12);
        let event = block(2, 24);
        let end = block(3, 36);
        let previous = FeeRecipientCheckpoint {
            block_number: 1,
            block_hash: initial.header.hash.0,
            block_timestamp: 12,
        };
        db.commit_fee_recipient_range(None, previous, &[]).unwrap();
        set_registry_head(&db, 3);
        let (log, owner, _) = fee_log(syncer.contract, &event);
        push_head(&asserter, 3 + FOLLOW_DISTANCE);
        asserter.push_success(&initial);
        asserter.push_success(&end);
        asserter.push_success(&vec![log]);
        asserter.push_success(&Option::<Block>::None);
        assert!(syncer.sync_range().await.is_err());
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), Some(previous));
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), None);
    }

    #[tokio::test]
    async fn fee_sync_restarts_the_entire_range_on_a_fallback_endpoint() {
        let primary = Asserter::new();
        let fallback = Asserter::new();
        let db = Arc::new(NetworkDatabase::new_in_memory(&random_rsa(), "test").unwrap());
        let mut syncer = FeeRecipientSyncer {
            providers: vec![
                RootProvider::new(RpcClient::mocked(primary.clone())),
                RootProvider::new(RpcClient::mocked(fallback.clone())),
            ],
            db: db.clone(),
            contract: Address::repeat_byte(1),
            deployment_block: 1,
        };
        set_registry_head(&db, 1);
        let primary_end = block(1, 12);
        let mut fallback_end = primary_end.clone();
        fallback_end.header.hash = B256::repeat_byte(0xab);
        push_head(&primary, 1 + FOLLOW_DISTANCE);
        primary.push_success(&primary_end);
        primary.push_failure_msg("fee logs unavailable");
        push_head(&fallback, 1 + FOLLOW_DISTANCE);
        fallback.push_success(&fallback_end);
        fallback.push_success(&Vec::<Log>::new());
        fallback.push_success(&fallback_end);

        assert!(!syncer.sync_range().await.unwrap());
        // Empty logs from the fallback can only be committed with its checked end header.
        assert_eq!(
            db.fee_recipient_checkpoint().unwrap().unwrap().block_hash,
            fallback_end.header.hash.0,
        );

        // A responsive endpoint with a frozen safe head must also give the next endpoint a try.
        set_registry_head(&db, 2);
        push_head(&fallback, 1 + FOLLOW_DISTANCE);
        fallback.push_success(&fallback_end);
        let next_end = block(2, 24);
        push_head(&primary, 2 + FOLLOW_DISTANCE);
        primary.push_success(&fallback_end);
        primary.push_success(&next_end);
        primary.push_success(&Vec::<Log>::new());
        primary.push_success(&next_end);
        primary.push_success(&fallback_end);
        assert!(!syncer.sync_range().await.unwrap());
        assert_eq!(
            db.fee_recipient_checkpoint().unwrap().unwrap().block_number,
            2
        );
    }

    #[tokio::test]
    async fn fee_sync_reports_one_block_short_only_if_every_endpoint_is_one_block_behind() {
        struct Case {
            name: &'static str,
            checkpoint: bool,
            deployment_block: u64,
            registry_head: u64,
            // The head each endpoint reports, or `None` if its head request fails.
            heads: &'static [Option<u64>],
            // Text of the reported failure, or `None` for `Stall::OneBlockShort`.
            failure: Option<&'static str>,
        }
        const SHORT: Option<u64> = Some(1 + FOLLOW_DISTANCE);
        const DOWN: &str = "endpoint down";
        let cases = [
            Case {
                name: "one block short",
                checkpoint: true,
                deployment_block: 1,
                registry_head: 2,
                heads: &[SHORT],
                failure: None,
            },
            Case {
                name: "registry two blocks ahead",
                checkpoint: true,
                deployment_block: 1,
                registry_head: 3,
                heads: &[SHORT],
                failure: Some("with registry head 3"),
            },
            Case {
                name: "no checkpoint and safe head far behind",
                checkpoint: false,
                deployment_block: 10,
                registry_head: 10,
                heads: &[Some(FOLLOW_DISTANCE)],
                failure: Some("cannot index block 10"),
            },
            Case {
                name: "no checkpoint and no safe head",
                checkpoint: false,
                deployment_block: 10,
                registry_head: 10,
                heads: &[Some(FOLLOW_DISTANCE - 1)],
                failure: Some("cannot index block 10"),
            },
            Case {
                name: "no checkpoint and one block short",
                checkpoint: false,
                deployment_block: 10,
                registry_head: 10,
                heads: &[Some(9 + FOLLOW_DISTANCE)],
                failure: None,
            },
            Case {
                name: "failure, then one block short",
                checkpoint: true,
                deployment_block: 1,
                registry_head: 2,
                heads: &[None, SHORT],
                failure: Some(DOWN),
            },
            Case {
                name: "one block short, then failure",
                checkpoint: true,
                deployment_block: 1,
                registry_head: 2,
                heads: &[SHORT, None],
                failure: Some(DOWN),
            },
            Case {
                name: "every endpoint one block short",
                checkpoint: true,
                deployment_block: 1,
                registry_head: 2,
                heads: &[SHORT, SHORT],
                failure: None,
            },
        ];
        let initial = block(1, 12);
        let mut mismatches = Vec::new();
        for case in cases {
            let asserters: Vec<_> = case.heads.iter().map(|_| Asserter::new()).collect();
            let db = Arc::new(NetworkDatabase::new_in_memory(&random_rsa(), "test").unwrap());
            let mut syncer = FeeRecipientSyncer {
                providers: asserters
                    .iter()
                    .map(|asserter| RootProvider::new(RpcClient::mocked(asserter.clone())))
                    .collect(),
                db: db.clone(),
                contract: Address::repeat_byte(1),
                deployment_block: case.deployment_block,
            };
            let checkpoint = case.checkpoint.then_some(FeeRecipientCheckpoint {
                block_number: 1,
                block_hash: initial.header.hash.0,
                block_timestamp: 12,
            });
            if let Some(checkpoint) = checkpoint {
                db.commit_fee_recipient_range(None, checkpoint, &[])
                    .unwrap();
            }
            set_registry_head(&db, case.registry_head);
            for (asserter, head) in asserters.iter().zip(case.heads) {
                let Some(head) = head else {
                    asserter.push_failure_msg(DOWN);
                    continue;
                };
                push_head(asserter, *head);
                if case.checkpoint {
                    asserter.push_success(&initial);
                }
            }

            let result = syncer.sync_range().await;

            let matched = match (&result, case.failure) {
                (Err(Stall::OneBlockShort), None) => true,
                (Err(Stall::Failed(error)), Some(text)) => error.to_string().contains(text),
                _ => false,
            };
            // An endpoint that is one block short must still hand over to the next one.
            let every_endpoint_tried = asserters
                .iter()
                .all(|asserter| asserter.read_q().is_empty());
            let checkpoint_kept = db.fee_recipient_checkpoint().unwrap() == checkpoint;
            if !matched || !every_endpoint_tried || !checkpoint_kept {
                mismatches.push(format!(
                    "{}: {result:?}, every endpoint tried: {every_endpoint_tried}, checkpoint \
                     kept: {checkpoint_kept}",
                    case.name
                ));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }
}
