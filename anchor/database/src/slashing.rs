//! Slashing protection trait and implementations.
//!
//! This module provides a trait abstraction over slashing protection, allowing for:
//! - Production use with Lighthouse's SlashingDatabase (supports both file-based and in-memory
//!   SQLite)
//! - Testing with a no-op implementation that doesn't require any database operations
//!
//! The trait enables dependency injection and makes code testable without needing
//! slashing protection infrastructure.

use bls::PublicKeyBytes;
use slashing_protection::SlashingDatabase;

/// Trait for slashing protection implementations.
///
/// Provides an abstraction over slashing protection operations, allowing for
/// different implementations (e.g., file-based, in-memory, no-op for tests).
///
/// Currently only includes methods used by the eth crate. Additional methods
/// (check_and_insert_block_proposal, check_and_insert_attestation, pruning, etc.)
/// can be added when needed for other crates.
pub trait SlashingProtection: Send + Sync {
    /// Register a validator in the slashing protection database. Historical replay must
    /// preserve the enabled or disabled status of validators already registered.
    ///
    /// This must be called before the validator can sign any blocks or attestations.
    /// Returns an error if registration fails.
    fn register_validator(&self, public_key: PublicKeyBytes, live: bool) -> Result<(), String>;
}

/// Wrapper implementation for Lighthouse's SlashingDatabase.
///
/// This implementation uses SQLite for slashing protection data, which can be either
/// file-based (persistent) or in-memory depending on how the SlashingDatabase was created.
impl SlashingProtection for SlashingDatabase {
    fn register_validator(&self, public_key: PublicKeyBytes, live: bool) -> Result<(), String> {
        let result = if live {
            SlashingDatabase::register_validator(self, public_key)
        } else {
            self.with_transaction(|tx| {
                if self
                    .get_validator_id_with_status(tx, &public_key)?
                    .is_none()
                {
                    self.register_validators_in_txn(std::iter::once(&public_key), tx)?;
                }
                Ok(())
            })
        };
        result.map_err(|e| format!("Failed to register validator: {e:?}"))
    }
}

/// No-op slashing protection implementation for testing.
///
/// This implementation always allows all operations and performs no persistence.
/// It should **only** be used in test code where actual slashing protection is not required.
#[cfg(feature = "test-utils")]
#[derive(Debug, Clone, Copy, Default)]
pub struct NoOpSlashingProtection;

#[cfg(feature = "test-utils")]
impl NoOpSlashingProtection {
    /// Create a new no-op slashing protection instance.
    pub fn new() -> Self {
        Self
    }
}

#[cfg(feature = "test-utils")]
impl SlashingProtection for NoOpSlashingProtection {
    fn register_validator(&self, _public_key: PublicKeyBytes, _live: bool) -> Result<(), String> {
        Ok(())
    }
}
