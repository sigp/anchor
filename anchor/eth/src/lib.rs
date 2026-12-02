pub use sync::{Config, SsvEventSyncer};
mod error;
mod event_parser;
pub mod event_processor;
pub mod generated;
pub mod index_sync;
mod metrics;
mod sync;
pub mod util;
pub mod voluntary_exit_processor;
pub use database::SlashingProtection;
pub use metrics::EXECUTION_EVENTS_PROCESSED;

#[cfg(test)]
extern crate self as eth;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_fixtures;
