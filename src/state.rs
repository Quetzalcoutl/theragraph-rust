//! Application state shared across all top-level services.
//!
//! Extracted from `main.rs` so the struct and its dependencies can be
//! imported by sub-modules (`event_processor`, `indexer`) without
//! reaching into the binary entry point.

use std::sync::Arc;
use tokio::sync::broadcast;

use crate::{
    config::Config,
    database::{IndexerDb, RankerDb},
    kafka::KafkaProducer,
    recommendation,
};

/// Shared application state passed to every service via `Arc<AppState>`.
pub struct AppState {
    pub config: Arc<Config>,
    /// The ranker's own database.
    pub ranker_db: RankerDb,
    /// Dedicated small pool on the same database for the chain follower.
    /// Keeps cursor writes latency-bound regardless of recommendation update bursts.
    /// Size controlled by INDEXER_POOL_SIZE (default 5).
    pub cursor_db: RankerDb,
    /// The indexer's database: every feed read and every signal write.
    pub indexer_db: IndexerDb,
    pub kafka: KafkaProducer,
    pub shutdown: broadcast::Sender<()>,
    pub rec_cache: Option<recommendation::cache::RecCache>,
    pub graph_client: Arc<dyn recommendation::graph_client::GraphTraversal>,
    /// RS-03: TaskTracker for fire-and-forget graph write tasks.
    pub task_tracker: Arc<tokio_util::task::TaskTracker>,
}
