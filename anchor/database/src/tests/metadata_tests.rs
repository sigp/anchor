use std::path::Path;

use rusqlite::{Connection, params};
use tempfile::TempDir;

use crate::{
    DatabaseError, schema,
    test_utils::{generators, queries},
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FeeRecipientChange, FeeRecipientCheckpoint, NetworkDatabase, PendingStateUpdates,
        test_utils::commit_and_publish,
    };

    const TEST_NETWORK_1: &str = "testnet1";
    const TEST_NETWORK_2: &str = "testnet2";
    const PRODUCTION_BASELINE_MIGRATION_VERSION: i32 = 1;
    const PRE_SHARE_KEY_INDEX_MIGRATION_VERSION: i32 = 2;
    const SHARE_KEY_INDEX_MIGRATION_VERSION: i32 = 3;
    const FEE_RECIPIENT_HISTORY_MIGRATION_VERSION: i32 = 4;
    const REGISTRATION_SCHEDULE_MIGRATION_VERSION: i32 = 5;
    const REGISTRY_RECOVERY_TARGET_MIGRATION_VERSION: i32 = 6;
    const CURRENT_SCHEMA_MIGRATIONS: [i32; 6] = [
        PRODUCTION_BASELINE_MIGRATION_VERSION,
        PRE_SHARE_KEY_INDEX_MIGRATION_VERSION,
        SHARE_KEY_INDEX_MIGRATION_VERSION,
        FEE_RECIPIENT_HISTORY_MIGRATION_VERSION,
        REGISTRATION_SCHEDULE_MIGRATION_VERSION,
        REGISTRY_RECOVERY_TARGET_MIGRATION_VERSION,
    ];
    const SEEDED_BLOCK_NUMBER: u64 = 42;

    #[test]
    fn fee_recipient_backfill_recovers_the_cutoff_after_a_v2_upgrade() {
        use types::Address;

        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.db");
        let owner = Address::repeat_byte(1);
        let historical_fee = Address::repeat_byte(2);
        let current_fee = Address::repeat_byte(3);
        let mut conn = Connection::open(&path).unwrap();
        schema::migrations::runner()
            .set_target(refinery::Target::Version(
                PRE_SHARE_KEY_INDEX_MIGRATION_VERSION,
            ))
            .run(&mut conn)
            .unwrap();
        conn.execute(
            "INSERT INTO metadata (schema_version, domain_type, block_number, network_name)
             VALUES (4, 0, ?1, ?2)",
            params![SEEDED_BLOCK_NUMBER, TEST_NETWORK_1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO owners (owner, fee_recipient) VALUES (?1, ?2)",
            params![owner.to_string(), current_fee.to_string()],
        )
        .unwrap();
        drop(conn);

        let key = generators::pubkey::random_rsa();
        let db = NetworkDatabase::new(&path, &key, TEST_NETWORK_1).unwrap();
        assert_eq!(db.state().get_last_processed_block(), SEEDED_BLOCK_NUMBER);
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), None);

        let changes = [
            FeeRecipientChange {
                block_number: 1,
                log_index: 0,
                block_timestamp: 12,
                owner,
                recipient: historical_fee,
            },
            FeeRecipientChange {
                block_number: 3,
                log_index: 0,
                block_timestamp: 36,
                owner,
                recipient: current_fee,
            },
        ];
        db.commit_fee_recipient_range(
            None,
            FeeRecipientCheckpoint {
                block_number: 4,
                block_hash: [4; 32],
                block_timestamp: 48,
            },
            &changes,
        )
        .unwrap();
        assert_eq!(
            db.fee_recipient_at(owner, 24).unwrap(),
            Some(historical_fee)
        );
        assert_eq!(db.state().get_last_processed_block(), SEEDED_BLOCK_NUMBER);
        let conn = db.connection().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT fee_recipient FROM owners WHERE owner = ?1",
                [owner.to_string()],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
            current_fee.to_string(),
        );
    }

    #[test]
    fn public_v4_upgrade_preserves_fee_history_and_registry_progress() {
        use types::Address;

        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.db");
        let mut conn = Connection::open(&path).unwrap();
        let public_v4 =
            refinery::Runner::new(&migrations_through(FEE_RECIPIENT_HISTORY_MIGRATION_VERSION))
                .set_grouped(true);
        public_v4.run(&mut conn).unwrap();
        let owner = Address::repeat_byte(1);
        let recipient = Address::repeat_byte(2);
        let checkpoint = FeeRecipientCheckpoint {
            block_number: 4,
            block_hash: [4; 32],
            block_timestamp: 48,
        };
        conn.execute(
            "INSERT INTO metadata (schema_version, domain_type, block_number, network_name, max_operator_id_seen)
             VALUES (4, 0, ?1, ?2, 7)",
            params![SEEDED_BLOCK_NUMBER, TEST_NETWORK_1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fee_recipient_history (block_number, log_index, block_timestamp, owner, recipient)
             VALUES (2, 0, 24, ?1, ?2)",
            params![owner.as_slice(), recipient.as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fee_recipient_checkpoint (singleton, block_number, block_hash, block_timestamp)
             VALUES (1, ?1, ?2, ?3)",
            params![checkpoint.block_number, checkpoint.block_hash.as_slice(), checkpoint.block_timestamp],
        )
        .unwrap();
        drop(conn);

        let db =
            NetworkDatabase::new(&path, &generators::pubkey::random_rsa(), TEST_NETWORK_1).unwrap();
        assert_eq!(db.registry_progress().unwrap(), (SEEDED_BLOCK_NUMBER, None));
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), Some(checkpoint));
        db.set_fee_recipient_checkpoint_verified(true);
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), Some(recipient));
        let mut conn = db.connection().unwrap();
        assert_eq!(get_metadata_max_operator_id_seen(&conn), Some(7));

        // The older binary has no V5 migration, even though it recognizes V4.
        let err = public_v4.run(&mut *conn).unwrap_err();
        assert!(
            matches!(err.kind(), refinery::error::Kind::MissingVersion(m)
            if m.version() == REGISTRATION_SCHEDULE_MIGRATION_VERSION)
        );
        assert_eq!(
            get_applied_migration_versions(&conn),
            CURRENT_SCHEMA_MIGRATIONS
        );
    }

    #[test]
    fn v5_upgrade_keeps_the_registry_cursor_without_starting_recovery() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.db");
        let mut conn = Connection::open(&path).unwrap();
        let v5 =
            refinery::Runner::new(&migrations_through(REGISTRATION_SCHEDULE_MIGRATION_VERSION));
        v5.run(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO metadata (domain_type, network_name, block_number, registration_covered_block,
             registration_fork_epoch) VALUES (0, ?1, ?2, ?2, 2)",
            params![TEST_NETWORK_1, SEEDED_BLOCK_NUMBER],
        ).unwrap();
        drop(conn);

        let db =
            NetworkDatabase::new(&path, &generators::pubkey::random_rsa(), TEST_NETWORK_1).unwrap();
        assert_eq!(
            db.registry_progress().unwrap(),
            (
                SEEDED_BLOCK_NUMBER,
                Some(crate::RegistryForkSchedule {
                    epoch: Some(2),
                    covered_block: SEEDED_BLOCK_NUMBER
                })
            )
        );
        assert_eq!(db.registry_recovery_target().unwrap(), None);
        let err = v5.run(&mut *db.connection().unwrap()).unwrap_err();
        assert!(
            matches!(err.kind(), refinery::error::Kind::MissingVersion(m)
            if m.version() == REGISTRY_RECOVERY_TARGET_MIGRATION_VERSION)
        );
    }

    #[test]
    fn old_private_v4_is_rejected_without_altering_registration_history() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.db");
        let mut conn = Connection::open(&path).unwrap();
        let mut old_private = migrations_through(SHARE_KEY_INDEX_MIGRATION_VERSION);
        old_private.push(
            refinery::Migration::unapplied(
                "V4__registration_fork_schedule",
                include_str!("../migrations/V5__registration_fork_schedule.sql"),
            )
            .unwrap(),
        );
        refinery::Runner::new(&old_private).run(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO metadata (schema_version, domain_type, block_number, network_name, registration_fork_epoch, registration_covered_block)
             VALUES (4, 0, ?1, ?2, 2, ?1)",
            params![SEEDED_BLOCK_NUMBER, TEST_NETWORK_1],
        ).unwrap();
        drop(conn);

        let err = schema::ensure_up_to_date(&path, TEST_NETWORK_1).unwrap_err();
        assert!(matches!(err, DatabaseError::MigrationError(ref msg)
            if msg.contains("V4__registration_fork_schedule") && msg.contains("V4__proposer_preference_fee_history")));
        let conn = Connection::open(&path).unwrap();
        assert_eq!(get_applied_migration_versions(&conn), [1, 2, 3, 4]);
        let progress: (u64, u64, u64) = conn.query_row(
            "SELECT block_number, registration_fork_epoch, registration_covered_block FROM metadata",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(progress, (SEEDED_BLOCK_NUMBER, 2, SEEDED_BLOCK_NUMBER));
    }

    fn migrations_through(version: i32) -> Vec<refinery::Migration> {
        schema::migrations::runner()
            .get_migrations()
            .iter()
            .filter(|migration| migration.version() <= version)
            .cloned()
            .collect()
    }

    #[test]
    fn test_new_database_creation() {
        // Arrange: create a fresh database path.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");

        // Act: initialize the database through the runtime path.
        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1).expect("Failed to create new database");

        // Assert: fresh DBs apply the baseline and all refinery upgrades.
        let conn = Connection::open(&db_path).expect("Failed to open database");
        let metadata = queries::get_metadata(&conn).expect("Failed to get metadata");
        assert_eq!(metadata.network_name, TEST_NETWORK_1);
        assert_eq!(metadata.block_number, 0);
        assert_eq!(
            get_applied_migration_versions(&conn),
            CURRENT_SCHEMA_MIGRATIONS
        );
        assert!(
            has_validator_index(&conn),
            "the first refinery migration should create the validator index"
        );
        assert_eq!(get_metadata_max_operator_id_seen(&conn), Some(0));
    }

    #[test]
    fn test_network_name_validation() {
        // Arrange: initialize a database for one network.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1).expect("Failed to create database");

        // Act: reopen it with a different network name.
        let result = schema::ensure_up_to_date(&db_path, TEST_NETWORK_2);

        // Assert: runtime network validation still rejects mismatches.
        assert!(result.is_err(), "Should fail with incorrect network");
        match result.unwrap_err() {
            DatabaseError::AlreadyPresent(msg) => {
                assert!(
                    msg.contains(TEST_NETWORK_1) && msg.contains(TEST_NETWORK_2),
                    "Error should mention both networks: {msg}"
                );
            }
            other => panic!("Expected AlreadyPresent error, got: {other:?}"),
        }
    }

    #[test]
    fn test_network_name_validation_success() {
        // Arrange: initialize a database for the target network.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1).expect("Failed to create database");

        // Act/Assert: reopening a refinery-managed DB for the same network succeeds.
        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1)
            .expect("Should succeed with correct network");
    }

    #[test]
    fn test_manual_v1_adoption() {
        // Arrange: create a real shipped manual v1 DB. This is the production state we observed
        // in the copied mainnet data dir, so the cutover should adopt it by stamping refinery V1
        // and then running the combined refinery V2 upgrade.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        create_manual_v1_database(&db_path);

        // Act: adopt it into refinery and apply all pending migrations.
        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1).expect("Adoption should succeed");

        // Assert: runtime state is preserved and refinery history includes every migration.
        let conn = Connection::open(&db_path).expect("Failed to open adopted database");
        let metadata = queries::get_metadata(&conn).expect("Failed to get metadata");
        assert_eq!(metadata.network_name, TEST_NETWORK_1);
        assert_eq!(metadata.block_number, SEEDED_BLOCK_NUMBER);
        assert_eq!(get_metadata_max_operator_id_seen(&conn), None);
        let schedule: (Option<u64>, Option<u64>) = conn
            .query_row(
                "SELECT registration_fork_epoch, registration_covered_block FROM metadata",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            schedule,
            (None, None),
            "adopted history must remain unmarked"
        );
        assert_eq!(
            get_applied_migration_versions(&conn),
            CURRENT_SCHEMA_MIGRATIONS
        );
        assert!(
            has_validator_index(&conn),
            "the first refinery migration should create the validator index"
        );
        assert_skipped_operator_add_round_trip(&conn, 7);
    }

    #[test]
    fn test_stamped_v1_restart_recovers_and_applies_pending_migrations() {
        // Arrange: create the exact restart state after the bridge stamps V1 into
        // `refinery_schema_history` but before the later runtime call applies V2.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        create_manual_v1_database(&db_path);
        let mut conn =
            Connection::open(&db_path).expect("Failed to open stamped v1 database for setup");
        schema::stamp_baseline_for_tests(&mut conn).expect("Failed to stamp refinery baseline");
        drop(conn);

        // Act: restart through the normal cutover path.
        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1)
            .expect("Restart should recover and apply pending migrations");

        // Assert: the retry applies pending migrations and initializes runtime metadata fields.
        let conn = Connection::open(&db_path).expect("Failed to reopen recovered database");
        let metadata = queries::get_metadata(&conn).expect("Failed to get metadata");
        assert_eq!(metadata.network_name, TEST_NETWORK_1);
        assert_eq!(metadata.block_number, SEEDED_BLOCK_NUMBER);
        assert_eq!(get_metadata_max_operator_id_seen(&conn), None);
        assert_eq!(
            get_applied_migration_versions(&conn),
            CURRENT_SCHEMA_MIGRATIONS
        );
        assert!(
            has_validator_index(&conn),
            "the resumed cutover should still create the validator index"
        );
        assert_skipped_operator_add_round_trip(&conn, 8);
    }

    #[test]
    fn test_refinery_managed_restart_without_metadata_row_recovers() {
        // Arrange: create the partial fresh-DB state after refinery has applied the migrations and
        // written `refinery_schema_history`, but before `ensure_metadata_row()` has
        // inserted the singleton metadata row.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        let mut conn = Connection::open(&db_path)
            .expect("Failed to open partial refinery-managed database for setup");
        schema::run_migrations_for_tests(&mut conn).expect("Failed to apply refinery migrations");
        drop(conn);

        // Act: restart through the normal runtime path.
        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1)
            .expect("Restart should recover and insert metadata row");

        // Assert: the metadata row is created and the database is fully initialized.
        let conn = Connection::open(&db_path).expect("Failed to reopen recovered database");
        let metadata = queries::get_metadata(&conn).expect("Failed to get metadata");
        assert_eq!(metadata.network_name, TEST_NETWORK_1);
        assert_eq!(metadata.block_number, 0);
        assert_eq!(get_metadata_max_operator_id_seen(&conn), Some(0));
        assert_eq!(
            get_applied_migration_versions(&conn),
            CURRENT_SCHEMA_MIGRATIONS
        );
        assert!(
            has_validator_index(&conn),
            "the recovered fresh DB should still have the validator index"
        );
    }

    #[test]
    fn test_v2_upgrade_preserves_legacy_rows_with_the_same_share_pair() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let mut conn = Connection::open(&db_path).unwrap();
        schema::migrations::runner()
            .set_target(refinery::Target::Version(
                PRE_SHARE_KEY_INDEX_MIGRATION_VERSION,
            ))
            .run(&mut conn)
            .unwrap();

        // Store only opaque identifiers to exercise the migration of existing data.
        conn.execute(
            "INSERT INTO metadata (schema_version, domain_type, network_name) VALUES (4, 0, ?1)",
            [TEST_NETWORK_1],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO operators (operator_id, public_key, owner_address)
             VALUES (1, 'operator', 'owner');
             INSERT INTO clusters (cluster_id, owner) VALUES (X'01', 'owner');
             INSERT INTO cluster_members (cluster_id, operator_id) VALUES (X'01', 1);
             INSERT INTO validators (validator_pubkey, cluster_id)
             VALUES ('validator-a', X'01'), ('validator-b', X'01');
             INSERT INTO shares (validator_pubkey, cluster_id, operator_id, share_pubkey)
             VALUES ('validator-a', X'01', 1, 'share'), ('validator-b', X'01', 1, 'share');",
        )
        .unwrap();
        drop(conn);

        schema::ensure_up_to_date(&db_path, TEST_NETWORK_1).unwrap();

        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(
            get_applied_migration_versions(&conn),
            CURRENT_SCHEMA_MIGRATIONS
        );
        let mut stmt = conn
            .prepare(
                "SELECT validator_pubkey FROM shares
                 WHERE operator_id = 1 AND share_pubkey = 'share' ORDER BY validator_pubkey",
            )
            .unwrap();
        let validators: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(validators, ["validator-a", "validator-b"]);
    }

    #[test]
    fn test_unsupported_manual_schema_version_rejection() {
        // Arrange: create a pre-refinery Anchor DB that looks like metadata-backed Anchor, but
        // carries an unsupported manual schema version. The cutover only adopts the real shipped
        // schema-v1 layout.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        create_manual_database_with_schema_version(&db_path, 2);

        // Act: try to open it through the cutover path.
        let err = schema::ensure_up_to_date(&db_path, TEST_NETWORK_1)
            .expect_err("Unsupported manual schema version should be rejected");

        // Assert: manual schemas newer than the shipped baseline are rejected explicitly.
        assert!(
            err.to_string().contains("unsupported pre-refinery"),
            "Error should mention unsupported pre-refinery database"
        );
    }

    #[test]
    fn test_legacy_database_rejection() {
        // Arrange: create a legacy pre-metadata Anchor DB.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        create_legacy_database(&db_path);

        // Act: try to open it through the cutover path.
        let err = schema::ensure_up_to_date(&db_path, TEST_NETWORK_1)
            .expect_err("Failed to detect outdated database");

        // Assert: pre-metadata DBs are still rejected.
        assert!(
            err.to_string().contains("unsupported pre-refinery"),
            "Error should mention unsupported pre-refinery database"
        );
    }

    #[test]
    fn test_unknown_database_rejection() {
        // Arrange: create a database that does not look like Anchor.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");
        create_unknown_database(&db_path);

        // Act: try to open it as an Anchor DB.
        let result = schema::ensure_up_to_date(&db_path, TEST_NETWORK_1);

        // Assert: unknown schemas are rejected.
        assert!(result.is_err(), "Should reject unknown database");
        match result.unwrap_err() {
            DatabaseError::AlreadyPresent(msg) => {
                assert!(
                    msg.contains("Unknown database schema"),
                    "Should mention unknown schema"
                );
            }
            other => panic!("Expected AlreadyPresent error, got: {other:?}"),
        }
    }

    #[test]
    fn test_block_number_operations() {
        // Arrange: create an in-memory database and begin a transaction.
        let pubkey = generators::pubkey::random_rsa();
        let db = NetworkDatabase::new_in_memory(&pubkey, TEST_NETWORK_1)
            .expect("Failed to create database");

        let initial_block = db.state().get_last_processed_block();
        assert_eq!(initial_block, 0, "Initial block should be 0");

        let new_block = 12345u64;
        let mut conn = db.connection().expect("Failed to get connection");
        let tx = conn.transaction().expect("Failed to start transaction");
        let mut pending = PendingStateUpdates::default();

        // Act: update the processed block through the normal transaction path.
        db.processed_block_tx(new_block, None, &tx, &mut pending)
            .expect("Failed to update block");
        commit_and_publish(&db, tx, pending);

        // Assert: the state reflects the committed block.
        let updated_block = db.state().get_last_processed_block();
        assert_eq!(updated_block, new_block, "Block number should be updated");
    }

    fn create_manual_v1_database(db_path: &Path) {
        create_manual_database_with_schema_version(db_path, 1);
    }

    fn create_manual_database_with_schema_version(db_path: &Path, schema_version: u32) {
        let conn = Connection::open(db_path).expect("Failed to create manual v1 database");
        conn.execute_batch(include_str!("../migrations/V1__production_baseline.sql"))
            .expect("Failed to create production baseline schema");
        // Seed the metadata row exactly the way shipped schema-v1 databases look on disk. There
        // is no network_name yet; the cutover fills that after V2 runs. The generic
        // `schema_version` parameter lets us reuse the same physical schema for rejection tests
        // that model unsupported manual versions.
        conn.execute(
            "INSERT INTO metadata (schema_version, domain_type, block_number)
             VALUES (?1, ?2, ?3)",
            params![schema_version, 0, SEEDED_BLOCK_NUMBER],
        )
        .expect("Failed to insert manual v1 metadata");
    }

    fn create_legacy_database(db_path: &Path) {
        let conn = Connection::open(db_path).expect("Failed to create legacy database");
        // Older pre-metadata Anchor DBs were detected by the singleton `block` table rather than a
        // `metadata` row. Keep this fixture minimal so the rejection path stays obvious.
        conn.execute(
            "CREATE TABLE block (block_number INTEGER NOT NULL DEFAULT 0)",
            [],
        )
        .expect("Failed to create legacy block table");
        conn.execute("INSERT INTO block (block_number) VALUES (42)", [])
            .expect("Failed to insert legacy block");
    }

    fn create_unknown_database(db_path: &Path) {
        let conn = Connection::open(db_path).expect("Failed to create unknown database");
        // This intentionally looks like a random SQLite file with no Anchor markers so the
        // database-type classifier has to fall through to `Unknown`.
        conn.execute(
            "CREATE TABLE unknown_table (id INTEGER PRIMARY KEY, data TEXT)",
            [],
        )
        .expect("Failed to create unknown table");
    }

    fn get_applied_migration_versions(conn: &Connection) -> Vec<i32> {
        let mut stmt = conn
            .prepare("SELECT version FROM refinery_schema_history ORDER BY version")
            .expect("Failed to prepare migration history query");
        stmt.query_map([], |row| row.get(0))
            .expect("Failed to query migration history")
            .map(|row| row.expect("Failed to parse migration version"))
            .collect()
    }

    fn get_metadata_max_operator_id_seen(conn: &Connection) -> Option<u64> {
        conn.query_row("SELECT max_operator_id_seen FROM metadata", [], |row| {
            row.get(0)
        })
        .expect("Failed to query max_operator_id_seen")
    }

    fn has_validator_index(conn: &Connection) -> bool {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_validators_validator_index'",
            [],
            |_| Ok(()),
        )
        .is_ok()
    }

    fn assert_skipped_operator_add_round_trip(conn: &Connection, operator_id: u64) {
        let expected_reason = "migration coverage";

        conn.execute(
            "INSERT INTO skipped_operator_adds (operator_id, reason) VALUES (?1, ?2)",
            params![operator_id, expected_reason],
        )
        .expect("Failed to insert skipped operator marker");

        let actual_reason: String = conn
            .query_row(
                "SELECT reason FROM skipped_operator_adds WHERE operator_id = ?1",
                params![operator_id],
                |row| row.get(0),
            )
            .expect("Failed to read skipped operator marker");

        assert_eq!(
            actual_reason, expected_reason,
            "the V2 migration should materialize a writable skipped_operator_adds table"
        );
    }
}
