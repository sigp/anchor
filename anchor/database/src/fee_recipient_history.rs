use std::{sync::atomic::Ordering, time::Duration};

use rusqlite::{Connection, OptionalExtension, params};
use tokio::time::{Instant, sleep_until};
use types::Address;

use crate::{DatabaseError, NetworkDatabase};

/// Last execution block whose entire preceding fee-event range has been applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeRecipientCheckpoint {
    pub block_number: u64,
    pub block_hash: [u8; 32],
    pub block_timestamp: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct FeeRecipientChange {
    pub block_number: u64,
    pub log_index: u64,
    pub block_timestamp: u64,
    pub owner: Address,
    pub recipient: Address,
}

fn read_checkpoint(conn: &Connection) -> rusqlite::Result<Option<FeeRecipientCheckpoint>> {
    conn.query_one(
        "SELECT block_number, block_hash, block_timestamp FROM fee_recipient_checkpoint",
        [],
        |row| {
            Ok(FeeRecipientCheckpoint {
                block_number: row.get(0)?,
                block_hash: row.get(1)?,
                block_timestamp: row.get(2)?,
            })
        },
    )
    .optional()
}

impl NetworkDatabase {
    pub fn fee_recipient_checkpoint(
        &self,
    ) -> Result<Option<FeeRecipientCheckpoint>, DatabaseError> {
        let conn = self.connection()?;
        Ok(read_checkpoint(&conn)?)
    }

    pub fn set_fee_recipient_checkpoint_verified(&self, verified: bool) {
        self.fee_recipient_checkpoint_verified
            .store(verified, Ordering::Release);
    }

    /// Append an already fetched, validated range and advance coverage, even for an empty range.
    pub fn commit_fee_recipient_range(
        &self,
        previous: Option<FeeRecipientCheckpoint>,
        end: FeeRecipientCheckpoint,
        changes: &[FeeRecipientChange],
    ) -> Result<(), DatabaseError> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        if read_checkpoint(&tx)? != previous {
            return Err(DatabaseError::SQLError(
                "fee recipient checkpoint changed before committing the range".into(),
            ));
        }
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO fee_recipient_history (block_number, log_index, block_timestamp, owner, recipient)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for change in changes {
                insert.execute(params![
                    change.block_number,
                    change.log_index,
                    change.block_timestamp,
                    change.owner.as_slice(),
                    change.recipient.as_slice(),
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO fee_recipient_checkpoint (singleton, block_number, block_hash, block_timestamp)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT (singleton) DO UPDATE SET block_number = excluded.block_number,
                 block_hash = excluded.block_hash, block_timestamp = excluded.block_timestamp",
            params![end.block_number, end.block_hash.as_slice(), end.block_timestamp],
        )?;
        tx.commit()?;
        self.set_fee_recipient_checkpoint_verified(true);
        Ok(())
    }

    pub fn reset_fee_recipient_history(&self) -> Result<(), DatabaseError> {
        self.set_fee_recipient_checkpoint_verified(false);
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM fee_recipient_checkpoint", [])?;
        tx.execute("DELETE FROM fee_recipient_history", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Read the fee as of the inclusive cutoff, only with verified coverage strictly beyond it.
    /// The Lighthouse callback is synchronous, so a busy connection defers to its next poll.
    pub fn fee_recipient_at(
        &self,
        owner: Address,
        cutoff: u64,
    ) -> Result<Option<Address>, DatabaseError> {
        let Some(conn) = self.conn_pool.try_get() else {
            return Ok(None);
        };
        self.read_fee_recipient_at(&conn, owner, cutoff)
    }

    /// Give a decided block signer a bounded chance to acquire the single network DB connection.
    /// Only a busy connection is retried. Missing coverage or an unverified checkpoint defers
    /// signing.
    pub async fn fee_recipient_at_until(
        &self,
        owner: Address,
        cutoff: u64,
        deadline: Instant,
    ) -> Result<Option<Address>, DatabaseError> {
        loop {
            if let Some(conn) = self.conn_pool.try_get() {
                return self.read_fee_recipient_at(&conn, owner, cutoff);
            }
            let now = Instant::now();
            if !self
                .fee_recipient_checkpoint_verified
                .load(Ordering::Acquire)
                || now >= deadline
            {
                return Ok(None);
            }
            sleep_until(deadline.min(now + Duration::from_millis(5))).await;
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    fn read_fee_recipient_at(
        &self,
        conn: &Connection,
        owner: Address,
        cutoff: u64,
    ) -> Result<Option<Address>, DatabaseError> {
        if !self
            .fee_recipient_checkpoint_verified
            .load(Ordering::Acquire)
        {
            return Ok(None);
        }
        let recipient = conn
            .prepare_cached(
                "SELECT COALESCE(
                     (SELECT recipient FROM fee_recipient_history
                      WHERE owner = ?1 AND block_timestamp <= ?2
                      ORDER BY block_number DESC, log_index DESC LIMIT 1),
                     ?1)
                 FROM fee_recipient_checkpoint WHERE block_timestamp > ?2",
            )?
            .query_row(params![owner.as_slice(), cutoff], |row| {
                row.get::<_, [u8; 20]>(0).map(Address::from)
            })
            .optional()?;
        Ok(recipient.filter(|_| {
            self.fee_recipient_checkpoint_verified
                .load(Ordering::Acquire)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::utils::generators::pubkey::random_rsa;

    fn checkpoint(block_number: u64, block_timestamp: u64) -> FeeRecipientCheckpoint {
        FeeRecipientCheckpoint {
            block_number,
            block_hash: [block_number as u8; 32],
            block_timestamp,
        }
    }

    #[test]
    fn fee_recipient_cutoff_is_inclusive_but_coverage_is_strict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("network.sqlite");
        let key = random_rsa();
        let db = NetworkDatabase::new(&path, &key, "test").unwrap();
        let owner = Address::repeat_byte(1);
        let unset_owner = Address::repeat_byte(2);
        let earlier = Address::repeat_byte(3);
        let winner = Address::repeat_byte(4);
        let later = Address::repeat_byte(5);
        let change = |block_number, block_timestamp, log_index, recipient| FeeRecipientChange {
            owner,
            recipient,
            block_number,
            block_timestamp,
            log_index,
        };
        let cutoff = checkpoint(2, 24);
        let later_empty_block = checkpoint(3, 36);
        let later_change = checkpoint(4, 48);

        // Reverse the two same-block log indices to ensure ordering does not depend on insertion.
        db.commit_fee_recipient_range(
            None,
            cutoff,
            &[
                change(1, 12, 5, earlier),
                change(2, 24, 9, winner),
                change(2, 24, 4, earlier),
            ],
        )
        .unwrap();
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), None);
        assert_eq!(db.fee_recipient_at(owner, 23).unwrap(), Some(earlier));

        db.commit_fee_recipient_range(Some(cutoff), later_empty_block, &[])
            .unwrap();
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), Some(winner));
        assert_eq!(
            db.fee_recipient_at(unset_owner, 24).unwrap(),
            Some(unset_owner)
        );

        db.commit_fee_recipient_range(
            Some(later_empty_block),
            later_change,
            &[change(4, 48, 0, later)],
        )
        .unwrap();
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), Some(winner));
        drop(db);

        let db = NetworkDatabase::new(&path, &key, "test").unwrap();
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), Some(later_change));
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), None);
        db.set_fee_recipient_checkpoint_verified(true);
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), Some(winner));
        db.reset_fee_recipient_history().unwrap();
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), None);
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), None);
    }

    #[test]
    fn failed_fee_history_range_does_not_commit_rows_or_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("network.sqlite");
        let db = NetworkDatabase::new(&path, &random_rsa(), "test").unwrap();
        let owner = Address::repeat_byte(1);
        let beginning = checkpoint(1, 12);
        let end = checkpoint(3, 36);
        let event = FeeRecipientChange {
            block_number: 2,
            log_index: 0,
            block_timestamp: 24,
            owner,
            recipient: Address::repeat_byte(2),
        };
        db.commit_fee_recipient_range(None, beginning, &[]).unwrap();
        assert!(
            db.commit_fee_recipient_range(Some(beginning), end, &[event, event])
                .is_err()
        );
        assert_eq!(db.fee_recipient_checkpoint().unwrap(), Some(beginning));
        assert_eq!(db.fee_recipient_at(owner, 24).unwrap(), None);
        db.commit_fee_recipient_range(Some(beginning), end, &[event])
            .unwrap();
        assert_eq!(
            db.fee_recipient_at(owner, 24).unwrap(),
            Some(event.recipient)
        );
    }
}
