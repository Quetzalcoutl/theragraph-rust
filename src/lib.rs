//! TheraGraph library crate
//!
//! The one declaration of the module tree: the binary (`main.rs`), the integration tests and the NIF all use these modules.

pub mod address;
pub mod api;
pub mod boards;
pub mod config;
pub mod contract;
pub mod crypto;
pub mod database;
pub mod error;
pub mod event_processor;
pub mod events;
pub mod indexer;
pub mod kafka;
pub mod recommendation;
pub mod state;
pub mod token_id;
#[cfg(feature = "nif")]
pub mod nif;

// Re-export commonly used types
pub use recommendation::*;
pub use kafka::KafkaProducer;
pub use config::Config;
pub use database::{IndexerDb, RankerDb};
pub use state::AppState;
pub use error::Result;
