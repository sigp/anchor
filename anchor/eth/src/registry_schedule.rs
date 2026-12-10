use database::{NetworkDatabase, RegistryForkSchedule};

use crate::error::ExecutionError;

/// Before event sync starts, establish whether every processed block could have received the
/// same registration verdict under the configured schedule.
pub(crate) async fn ensure_registry_schedule<F>(
    db: &NetworkDatabase,
    (last, stored): (u64, Option<RegistryForkSchedule>),
    deployment_block: u64,
    configured_epoch: Option<u64>,
    active_at: impl Fn(u64, u64) -> bool,
    block_time: impl Fn(u64) -> F,
) -> Result<(), ExecutionError>
where
    F: Future<Output = Result<u64, ExecutionError>>,
{
    let configured = RegistryForkSchedule {
        epoch: configured_epoch,
        covered_block: last,
    };
    if stored == Some(configured) {
        return Ok(());
    }

    // Missing coverage means an older reader processed those blocks with the rule unset.
    let covered = stored.map_or(0, |schedule| schedule.covered_block.min(last));
    let spans = [
        (0, covered, stored.and_then(|schedule| schedule.epoch)),
        (covered, last, None),
    ];
    for (start, end, previous_epoch) in spans {
        if start == end || previous_epoch == configured_epoch {
            continue;
        }
        let first = deployment_block.max(start + 1);
        if let Some((block, timestamp)) = incompatible_block(
            first,
            end,
            previous_epoch,
            configured_epoch,
            &active_at,
            &block_time,
        )
        .await?
        {
            db.reset_registry(last, stored, configured_epoch)
                .map_err(|error| ExecutionError::Database(error.to_string()))?;
            tracing::warn!(
                block_number = block,
                timestamp,
                previous_epoch,
                configured_epoch,
                "Reset incompatible registry history for replay from contract deployment"
            );
            return Ok(());
        }
    }

    db.record_registry_schedule(configured)
        .map_err(|error| ExecutionError::Database(error.to_string()))
}

/// Find a processed block where the registration rules actually differ. The cursor settles
/// most changes. If both rules are active there, the disagreement may lie earlier or entirely
/// between execution blocks. Check the first block, then bisect the remaining interval.
async fn incompatible_block<F>(
    first: u64,
    last: u64,
    previous_epoch: Option<u64>,
    configured_epoch: Option<u64>,
    active_at: &impl Fn(u64, u64) -> bool,
    block_time: &impl Fn(u64) -> F,
) -> Result<Option<(u64, u64)>, ExecutionError>
where
    F: Future<Output = Result<u64, ExecutionError>>,
{
    let (mut low, mut high) = (first, last);
    let mut block = last;
    while low <= high {
        let timestamp = block_time(block).await?;
        let active = |epoch| active_at(epoch, timestamp);
        let previous = previous_epoch.is_some_and(active);
        let configured = configured_epoch.is_some_and(active);
        if previous != configured {
            return Ok(Some((block, timestamp)));
        }
        if previous {
            if block == low {
                break;
            }
            high = block - 1;
        } else {
            if block == high {
                break;
            }
            low = block + 1;
        }
        block = if block == last {
            low
        } else {
            low + (high - low) / 2
        };
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use database::test_utils::{FileTestFixture, InMemoryTestFixture, TEST_NETWORK, assertions};
    use rusqlite::params;

    use super::*;

    async fn ensure_registry_schedule<F>(
        db: &NetworkDatabase,
        deployment_block: u64,
        epoch: Option<u64>,
        active_at: impl Fn(u64, u64) -> bool,
        block_time: impl Fn(u64) -> F,
    ) -> Result<(), ExecutionError>
    where
        F: Future<Output = Result<u64, ExecutionError>>,
    {
        super::ensure_registry_schedule(
            db,
            db.registry_progress().unwrap(),
            deployment_block,
            epoch,
            active_at,
            block_time,
        )
        .await
    }

    #[tokio::test]
    async fn restart_checks_only_history_processed_under_a_different_schedule() {
        // Each execution block in this fixture has its block number as its timestamp, and
        // epochs span ten seconds. SQL seeds history from older readers that recorded no epoch.
        let fixture = InMemoryTestFixture::new_empty();
        let db = &fixture.db;
        let early = Some(2);
        let late = Some(3);
        let cases = [
            // cursor, covered block, recorded epoch, configured epoch, RPC requests, resume
            (0, None, None, early, [].as_slice(), true),
            (0, None, None, None, &[], true),
            (0, Some(0), early, late, &[], true),
            (20, None, None, None, &[], true),
            (19, None, None, early, &[19], true),
            (20, None, None, early, &[20], false),
            (20, Some(20), early, early, &[], true),
            (20, Some(20), None, None, &[], true),
            (19, Some(19), early, late, &[19], true),
            (19, Some(19), early, None, &[19], true),
            (20, Some(20), early, None, &[20], false),
            (20, Some(20), early, late, &[20], false),
            (20, Some(20), late, early, &[20], false),
            (35, Some(35), late, early, &[35, 1, 18, 26], false),
            // Downgraded readers can advance the cursor without updating coverage.
            (19, Some(10), early, early, &[19], true),
            (20, Some(10), early, early, &[20], false),
            (19, Some(10), early, late, &[10, 19], true),
            (30, Some(10), early, late, &[10, 30], false),
            (30, Some(20), early, None, &[20], false),
            // Disregard coverage beyond the actual registry cursor.
            (19, Some(50), early, late, &[19], true),
        ];
        for (cursor, covered, recorded, configured, expected_requests, resume) in cases {
            db.connection()
                .unwrap()
                .execute(
                    "UPDATE metadata SET block_number = ?1, registration_covered_block = ?2,
                                     registration_fork_epoch = ?3",
                    params![cursor, covered, recorded],
                )
                .unwrap();
            let requested = RefCell::new(Vec::new());

            ensure_registry_schedule(
                db,
                1,
                configured,
                |epoch, time| time >= epoch * 10,
                |block| {
                    requested.borrow_mut().push(block);
                    std::future::ready(Ok(block))
                },
            )
            .await
            .unwrap();

            assert_eq!(requested.into_inner(), expected_requests);
            let expected_cursor = if resume { cursor } else { 0 };
            assert_eq!(
                db.registry_progress().unwrap(),
                (
                    expected_cursor,
                    Some(RegistryForkSchedule {
                        epoch: configured,
                        covered_block: expected_cursor
                    })
                )
            );
        }
    }

    const LAST_BLOCK: u64 = 20;
    const FORK_EPOCH: u64 = 2;

    // Seed an older reader's registry without schedule coverage. Reopening also loads
    // the cursor and nonce into the in-memory state just as operator startup does.
    fn legacy_registry() -> FileTestFixture {
        let fixture = FileTestFixture::new();
        let conn = fixture.db.connection().unwrap();
        conn.execute("UPDATE metadata SET block_number = ?1", [LAST_BLOCK])
            .unwrap();
        conn.execute(
            "INSERT INTO owners (owner, nonce) VALUES (?1, 7)
             ON CONFLICT(owner) DO UPDATE SET nonce = excluded.nonce",
            [fixture.cluster.owner.to_string()],
        )
        .unwrap();
        drop(conn);
        reopen(fixture)
    }

    fn reopen(mut fixture: FileTestFixture) -> FileTestFixture {
        drop(fixture.data.db);
        fixture.data.db = NetworkDatabase::new(&fixture.path, &fixture.data.pubkey, TEST_NETWORK)
            .expect("reopen file-backed registry");
        fixture
    }

    fn assert_registration_preserved(fixture: &FileTestFixture) {
        let db = &fixture.db;
        assert_eq!(db.state().get_last_processed_block(), LAST_BLOCK);
        assert_eq!(
            db.get_nonce_for_owner(fixture.cluster.owner).unwrap(),
            Some(7)
        );
        for operator in &fixture.operators {
            assertions::operator::exists_in_memory(db, operator);
        }
        assertions::cluster::exists_in_memory(db, &fixture.cluster);
        assertions::validator::exists_in_memory(db, &fixture.validator);
        let shares = db
            .get_share_pubkeys_for_validator(&fixture.validator.public_key)
            .unwrap();
        assert_eq!(shares.len(), fixture.shares.len());
        for share in &fixture.shares {
            assert_eq!(shares.get(&share.operator_id), Some(&share.share_pubkey));
        }
    }

    // Blocks 1..=10 precede both activations (timestamps 10..=19). Block 11
    // either lands exactly on the earlier activation (20) or skips to the later
    // activation (30). Blocks 12..=20 are after both.
    fn gap_timestamp(block: u64, eleventh_timestamp: u64) -> u64 {
        match block {
            1..=10 => block + 9,
            11 => eleventh_timestamp,
            12..=LAST_BLOCK => block + 19,
            _ => panic!("requested block {block} outside fixture"),
        }
    }

    #[tokio::test]
    async fn changing_epochs_requires_a_processed_block_between_the_activations() {
        // deployment, time of block 11, expected cursor after startup
        for (deployment, eleventh_timestamp, expected_cursor) in [
            (12, 20, LAST_BLOCK), // Only pre-deployment blocks used different rules.
            (1, 30, LAST_BLOCK),  // The later endpoint is outside the disagreement interval.
            (1, 20, 0),           // The earlier endpoint is inside that interval.
        ] {
            let fixture = legacy_registry();
            fixture
                .db
                .record_registry_schedule(RegistryForkSchedule {
                    epoch: Some(FORK_EPOCH),
                    covered_block: LAST_BLOCK,
                })
                .unwrap();

            ensure_registry_schedule(
                &fixture.db,
                deployment,
                Some(FORK_EPOCH + 1),
                |epoch, time| time >= epoch * 10,
                |block| {
                    assert!(block >= deployment);
                    std::future::ready(Ok(gap_timestamp(block, eleventh_timestamp)))
                },
            )
            .await
            .unwrap();

            let fixture = reopen(fixture);
            assert_eq!(
                fixture.db.registry_progress().unwrap(),
                (
                    expected_cursor,
                    Some(RegistryForkSchedule {
                        epoch: Some(FORK_EPOCH + 1),
                        covered_block: expected_cursor,
                    })
                ),
                "deployment {deployment}, block 11 timestamp {eleventh_timestamp}",
            );
            if expected_cursor == LAST_BLOCK {
                assert_registration_preserved(&fixture);
            } else {
                assert_eq!(fixture.db.state().metadata().length(), 0);
            }
        }
    }

    #[tokio::test]
    async fn unavailable_interior_header_keeps_the_recorded_schedule_and_registry() {
        let fixture = legacy_registry();
        let previous = RegistryForkSchedule {
            epoch: Some(FORK_EPOCH),
            covered_block: LAST_BLOCK,
        };
        fixture.db.record_registry_schedule(previous).unwrap();
        let requested = RefCell::new(Vec::new());

        let result = ensure_registry_schedule(
            &fixture.db,
            1,
            Some(FORK_EPOCH + 1),
            |epoch, time| time >= epoch * 10,
            |block| {
                requested.borrow_mut().push(block);
                std::future::ready(match block {
                    1 | LAST_BLOCK => Ok(gap_timestamp(block, 20)),
                    _ => Err(ExecutionError::RpcError("missing interior header".into())),
                })
            },
        )
        .await;

        assert!(matches!(result, Err(ExecutionError::RpcError(_))));
        assert_eq!(requested.into_inner(), [LAST_BLOCK, 1, 10]);
        let fixture = reopen(fixture);
        assert_eq!(
            fixture.db.registry_progress().unwrap(),
            (LAST_BLOCK, Some(previous))
        );
        assert_registration_preserved(&fixture);
    }

    #[tokio::test]
    async fn unavailable_then_compatible_header_preserves_file_backed_registry() {
        let fixture = legacy_registry();
        let result = ensure_registry_schedule(
            &fixture.db,
            1,
            Some(FORK_EPOCH),
            |_, _| panic!("missing timestamp cannot establish compatibility"),
            async |_| Err(ExecutionError::RpcError("unavailable".into())),
        )
        .await;

        assert!(matches!(result, Err(ExecutionError::RpcError(_))));
        let fixture = reopen(fixture);
        assert_eq!(fixture.db.registry_progress().unwrap(), (LAST_BLOCK, None));
        assert_registration_preserved(&fixture);

        ensure_registry_schedule(
            &fixture.db,
            1,
            Some(FORK_EPOCH),
            |epoch, timestamp| timestamp >= epoch * 10,
            async |_| Ok(19),
        )
        .await
        .unwrap();

        let fixture = reopen(fixture);
        assert_eq!(
            fixture.db.registry_progress().unwrap(),
            (
                LAST_BLOCK,
                Some(RegistryForkSchedule {
                    epoch: Some(FORK_EPOCH),
                    covered_block: LAST_BLOCK
                })
            )
        );
        assert_registration_preserved(&fixture);
    }

    /// Fail after registry rows have been removed but before the reset commits.
    #[tokio::test]
    async fn failed_reset_rolls_back_the_registry_and_cursor_on_reopen() {
        let fixture = legacy_registry();
        fixture
            .db
            .connection()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER interrupt_registry_reset BEFORE UPDATE OF block_number ON metadata
             WHEN NEW.block_number = 0 AND NOT EXISTS (SELECT 1 FROM validators)
             BEGIN SELECT RAISE(ABORT, 'interrupted registry reset'); END;",
            )
            .unwrap();

        let result = ensure_registry_schedule(
            &fixture.db,
            1,
            Some(FORK_EPOCH),
            |epoch, timestamp| timestamp >= epoch * 10,
            async |_| Ok(20),
        )
        .await;
        assert!(
            matches!(result, Err(ExecutionError::Database(ref error))
            if error.contains("interrupted registry reset")),
            "{result:?}"
        );
        assert_registration_preserved(&fixture);

        let fixture = reopen(fixture);
        assert_eq!(fixture.db.registry_progress().unwrap(), (LAST_BLOCK, None));
        assert_registration_preserved(&fixture);

        // The connection-local interruption is gone. Retry the same startup check on disk.
        ensure_registry_schedule(
            &fixture.db,
            1,
            Some(FORK_EPOCH),
            |epoch, timestamp| timestamp >= epoch * 10,
            async |_| Ok(20),
        )
        .await
        .unwrap();
        let fixture = reopen(fixture);
        assert_eq!(
            fixture.db.registry_progress().unwrap(),
            (
                0,
                Some(RegistryForkSchedule {
                    epoch: Some(FORK_EPOCH),
                    covered_block: 0
                })
            )
        );
        assert_eq!(
            fixture
                .db
                .get_nonce_for_owner(fixture.cluster.owner)
                .unwrap(),
            None
        );
        assert!(
            fixture
                .db
                .get_share_pubkeys_for_validator(&fixture.validator.public_key)
                .unwrap()
                .is_empty()
        );
    }
}
