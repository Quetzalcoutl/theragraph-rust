//! Real-time Event Processor
//!
//! Kafka consumer loop + event dispatcher.
//! Handler logic lives in sub-modules:
//!   • `elixir_db`        — all cross-DB queries (Candidate 5 seam)
//!   • `interaction`      — listing terms, and recording a signal about a work
//!   • `purchase_signals` — follows the indexer's `purchases` table
//!   • `observability`    — events that are only logged

pub(crate) mod elixir_db;
pub mod graph_sync;
mod interaction;
pub mod purchase_signals;
pub mod reconciliation;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::kafka::BlockchainEvent;
use crate::AppState;
use rdkafka::config::ClientConfig;
use rdkafka::consumer::{CommitMode, Consumer, StreamConsumer};
use rdkafka::message::Message;
use crate::database::{IndexerDb, RankerDb};
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{debug, error, info, instrument, warn};

/// Shared NFT metadata threaded through interaction handlers.
#[derive(Clone, Debug)]
pub(crate) struct NftMetadata {
    pub(crate) contract_type: String,
    pub(crate) creator_address: String,
    pub(crate) tags: Vec<String>,
}

// ─── EventDispatcher — testable without Kafka ─────────────────────────────────
//
// Contains only domain dependencies (pools, graph, cache).  No Kafka consumer,
// no shutdown channel.  `dispatch()` is the pure routing entry point; it can
// be constructed and tested with real or test pools without standing up Kafka.

pub(crate) struct EventDispatcher {
    pub(super) indexer_db:    IndexerDb,
    pub(super) graph_sync:    graph_sync::GraphSync<crate::recommendation::graph_client::DynGraphTransport>,
}

impl EventDispatcher {
    /// Map raw event type string directly to a handler. Unknown types are silently ignored.
    pub(super) async fn dispatch(&self, event: &BlockchainEvent) -> Result<()> {
        match event.event_type.as_str() {
            // ── Content ────────────────────────────────────────────────────
            // Persists price/max_copies onto the Nebula post vertex.
            "ListingUpdated"    => self.handle_listing_updated(event).await,

            "RoyaltyDistributed" => self.handle_royalty_distributed(event).await,

            // ── Observability-only (no recommendation signal) ──────────────
            "UsernameRegistered"         => self.log_username_registration(event),
            "ProfileUpdated"             => self.log_profile_update(event),
            "ProfileUpdatedExtended"     => self.log_profile_update_extended(event),
            "UserVerified"               => self.log_user_verified(event),
            "UserBlocked"                => self.log_user_blocked(event),
            "TipSent"                    => self.log_tip(event),
            "BadgeAwarded"               => self.log_badge(event),
            "EarningsWithdrawn"          => self.log_earnings_withdrawn(event),
            "ContentBurned"              => self.log_content_burned(event),
            "BurnedContentRevenue"       => self.log_burned_content_revenue(event),
            "TreasuryUpdated"            => self.log_treasury_updated(event),
            "PlatformFeeUpdated"         => self.log_platform_fee_updated(event),
            "TokensRecovered"            => self.log_tokens_recovered(event),

            _ => {
                debug!("Ignoring unknown event type: {}", event.event_type);
                Ok(())
            }
        }
    }
}

// ─── DLQ writer — isolated from Kafka message lifetime ───────────────────────

/// Persist a failed event to the dead-letter queue.
///
/// Extracted from the consumer loop so it can be tested independently and
/// so the schema knowledge lives in one place.
async fn write_failed_event(
    ranker_db:  &RankerDb,
    topic:      &str,
    partition:  i32,
    offset:     i64,
    payload:    Option<&str>,
    error_type: &str,
    error_msg:  &str,
) {
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sqlx::query(
            "INSERT INTO failed_events \
             (topic, partition, \"offset\", payload, \
              error_type, error_message) \
             VALUES ($1, $2, $3, $4, $5, $6)"
        )
        .bind(topic)
        .bind(partition)
        .bind(offset)
        .bind(payload)
        .bind(error_type)
        .bind(error_msg)
        .execute(ranker_db.pool()),
    )
    .await;

    match result {
        Ok(Err(de)) => error!("Failed to write to DLQ: {:?}", de),
        Err(_)      => error!("DLQ write timed out — event lost"),
        Ok(Ok(_))   => {}
    }
}

// ─── EventProcessor — thin Kafka wiring ──────────────────────────────────────

/// Consumes Kafka events and dispatches to EventDispatcher.
/// Only infra concerns live here; all domain logic is in EventDispatcher.
pub struct EventProcessor {
    consumer:       StreamConsumer,
    shutdown:       broadcast::Receiver<()>,
    /// Where an event that can never be processed is kept.
    ranker_db:      RankerDb,
    dispatcher:     EventDispatcher,
}

impl EventProcessor {
    pub fn new(
        config: &Config,
        ranker_db: RankerDb,
        indexer_db: IndexerDb,
        shutdown: broadcast::Receiver<()>,
        graph_client: Arc<dyn crate::recommendation::graph_client::GraphTraversal>,
    ) -> Result<Self> {
        let consumer: StreamConsumer = ClientConfig::new()
            .set("group.id", &config.kafka.group_id)
            .set("bootstrap.servers", &config.kafka.brokers)
            .set("enable.partition.eof", "false")
            .set("session.timeout.ms", "30000")
            .set("heartbeat.interval.ms", "10000")
            .set("request.timeout.ms", "60000")
            .set("socket.timeout.ms", "60000")
            .set("enable.auto.commit", "false")
            .set("auto.offset.reset", "earliest")
            .create()
            .map_err(|e| Error::kafka(format!("Failed to create consumer: {}", e)))?;

        consumer
            .subscribe(&["user.actions", "blockchain.events"])
            .map_err(|e| Error::kafka(format!("Failed to subscribe: {}", e)))?;

        Ok(Self {
            consumer,
            shutdown,
            ranker_db,
            dispatcher: EventDispatcher {
                indexer_db,
                graph_sync: graph_sync::GraphSync::new(
                    crate::recommendation::graph_client::GraphClient::from_dyn_traversal(graph_client)
                ),
            },
        })
    }

    /// Main event loop — reads Kafka, dispatches, commits on success.
    #[instrument(skip(self))]
    pub async fn run(mut self) -> Result<()> {
        info!("🎯 Starting real-time event processor");

        loop {
            tokio::select! {
                message = self.consumer.recv() => {
                    match message {
                        Ok(msg) => {
                            let payload_str = msg
                                .payload()
                                .and_then(|b| std::str::from_utf8(b).ok())
                                .map(str::to_owned);

                            match self.process_message(&msg).await {
                                Ok(()) => {
                                    if let Err(e) = self.consumer.commit_message(&msg, CommitMode::Async) {
                                        error!("Failed to commit offset: {:?}", e);
                                    }
                                }
                                Err(ref e) => {
                                    error!("Failed to process message: {:?}", e);
                                    let is_permanent = matches!(e,
                                        Error::Json(_) | Error::InvalidFormat { .. }
                                    );
                                    if is_permanent {
                                        if let Err(ce) = self.consumer.commit_message(&msg, CommitMode::Async) {
                                            error!("Failed to commit offset for poison-pill: {:?}", ce);
                                        }
                                        let error_type = match e {
                                            Error::Json(_)              => "json_parse",
                                            Error::InvalidFormat { .. } => "invalid_format",
                                            _                           => "permanent_unknown",
                                        };
                                        write_failed_event(
                                            &self.ranker_db,
                                            msg.topic(),
                                            msg.partition(),
                                            msg.offset(),
                                            payload_str.as_deref(),
                                            error_type,
                                            &format!("{e}"),
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                        Err(e) => error!("Kafka consumer error: {:?}", e),
                    }
                }
                result = self.shutdown.recv() => {
                    match result {
                        Ok(_) | Err(broadcast::error::RecvError::Closed) => {
                            info!("Event processor shutting down");
                            break;
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Shutdown channel lagged by {n} messages — continuing");
                        }
                    }
                }
            }
        }

        Ok(())
    }

    async fn process_message(
        &self,
        message: &rdkafka::message::BorrowedMessage<'_>,
    ) -> Result<()> {
        let payload = message
            .payload()
            .ok_or_else(|| Error::kafka("Empty message payload"))?;

        let event: BlockchainEvent = serde_json::from_slice(payload).map_err(Error::Json)?;
        self.dispatcher.dispatch(&event).await
    }
}

mod observability;


/// Spawn the event processor task. Parks until shutdown if Kafka is disabled.
pub fn spawn_event_processor(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    let shutdown_rx = state.shutdown.subscribe();

    tokio::spawn(async move {
        if !state.config.kafka.enabled {
            info!("Kafka disabled (KAFKA_ENABLED=false) — event processor not started");
            let mut rx = shutdown_rx;
            let _ = rx.recv().await;
            return;
        }

        let processor = match EventProcessor::new(
            &state.config,
            state.ranker_db.clone(),
            state.indexer_db.clone(),
            shutdown_rx,
            Arc::clone(&state.graph_client),
        ) {
            Ok(p) => p,
            Err(e) => {
                error!("Failed to create event processor: {:?}", e);
                return;
            }
        };

        if let Err(e) = processor.run().await {
            error!("Event processor failed: {:?}", e);
        }
    })
}
