// What the chain's events mean to the ranker, and the one way a sale becomes a signal.
//
// Likes, comments, saves, shares and views arrive through POST /api/v1/interactions; sales through `purchase_signals`.
// The chain events of the same names are not handled: they never recorded anything, and one path per signal is enough.

use crate::database::IndexerDb;
use crate::error::Result;
use crate::kafka::BlockchainEvent;
use crate::recommendation::preferences::{record_interaction, InteractionEvent, InteractionType};
use tracing::{info, warn};
use uuid::Uuid;

use super::EventDispatcher;

/// Convert a uint256 wei amount (decoded as a decimal string by the ABI
/// parser) into human-scale TREEZ units for Nebula's `double` price property.
///
/// Lazy-mint economy (2026-09-13): the Nebula graph is a recommendation/
/// scoring signal store, not the financial ledger — Postgres (`nfts.price`,
/// `DECIMAL(78,0)`, via theragraph-indexer) stays the wei-precise source of
/// truth. This lossy f64 approximation is only ever read back for scoring/
/// display in the graph, matching the same wei/1e18 conversion
/// `friendsz_indexer.ex` already does when it needs a human-scale TREEZ
/// amount instead of a raw wei string.
fn wei_str_to_treez(s: &str) -> f64 {
    s.parse::<f64>().unwrap_or(0.0) / 1e18
}

impl EventDispatcher {
    /// `ListingUpdated` — fires on a voucher's first redemption (same tx as its
    /// paired `ContentMinted`) and on every later `updateListing` call. Persists
    /// price/max_copies onto the Nebula post vertex (lazy-mint economy,
    /// 2026-09-13 — see migration 26 in theragraph-nebula/init/).
    ///
    /// No Postgres write here: theragraph-indexer (Elixir) owns the canonical
    /// `nfts.price`/`max_copies` row for this event. This handler is Nebula-only,
    /// same division of responsibility as every other graph_sync-only handler.
    pub(super) async fn handle_listing_updated(&self, event: &BlockchainEvent) -> Result<()> {
        let data = match &event.data {
            Some(d) => d,
            None => {
                warn!(
                    "handle_listing_updated: event has no data payload tx={:?} — skipping (producer bug?)",
                    event.transaction_hash
                );
                return Ok(());
            }
        };

        let original_token_id = data.get("original_token_id").and_then(|v| v.as_str()).unwrap_or("");
        if original_token_id.is_empty() {
            warn!(
                "handle_listing_updated: missing original_token_id in event tx={:?}, skipping",
                event.transaction_hash
            );
            return Ok(());
        }

        let price = data
            .get("price")
            .and_then(|v| v.as_str())
            .map(wei_str_to_treez)
            .unwrap_or(0.0);
        let max_copies = data
            .get("max_copies")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);

        info!(
            "🏷️ Listing updated: original_token_id={} price={} max_copies={}",
            original_token_id, price, max_copies
        );

        // VID-FIX: the vertex is keyed by the Postgres UUID (nfts.id), like every
        // other graph_sync write. This event's FIRST occurrence fires in the mint's
        // own `redeemVoucher` tx, so the Elixir consumer may not have inserted the
        // `nfts` row yet — best-effort, skip silently rather than block. Every
        // later `updateListing`-triggered occurrence is unaffected: real time has
        // passed since mint, so the row is reliably present by then.
        match super::elixir_db::lookup_nft_with_metadata(&self.indexer_db, &event.contract_address, original_token_id).await {
            Ok(Some((uuid, _meta))) => {
                if let Err(e) = self.graph_sync.sync_listing_updated(&uuid.to_string(), price, max_copies).await {
                    warn!("handle_listing_updated: Nebula sync_listing_updated failed: {e}");
                }
            }
            Ok(None) => {
                warn!(
                    "handle_listing_updated: NFT row not found yet for original_token_id={} (contract={}) — Nebula price/max_copies not synced this event",
                    original_token_id, event.contract_address
                );
            }
            Err(e) => {
                warn!("handle_listing_updated: elixir_db lookup failed: {e}");
            }
        }

        Ok(())
    }

    pub(super) async fn handle_royalty_distributed(&self, event: &BlockchainEvent) -> Result<()> {
        // SILENT-NULL-DATA-DROP: data=None on a royalty event is a producer-side bug.
        let data = match &event.data {
            Some(d) => d,
            None => {
                warn!("handle_royalty_distributed: event has no data payload tx={:?} — skipping",
                    event.transaction_hash);
                return Ok(());
            }
        };

        let token_id = data.get("token_id").and_then(|v| v.as_str()).unwrap_or("");
        let recipient = data.get("recipient").and_then(|v| v.as_str()).unwrap_or("");
        let amount = data.get("amount").and_then(|v| v.as_str()).unwrap_or("");

        // EMPTY-USER-ADDRESS: reject empty recipient.
        if recipient.is_empty() {
            warn!("handle_royalty_distributed: missing recipient in event tx={:?}, skipping",
                event.transaction_hash);
            return Ok(());
        }

        // Not a Purchase: a creator being paid did not choose to buy anything.
        info!(
            "💰 Processed royalty distribution: {} received {} for token {} (no rec signal recorded)",
            recipient, amount, token_id
        );
        Ok(())
    }
}

/// Record one signal about a work. Enriches from the Elixir DB (creator, tags, contract_type) and records there too:
/// `user_interactions` is the indexer's table, and feeds read it and the preferences it teaches from there.
/// Tag enrichment failure is non-fatal: records with Degraded status for later repair. `false`: a repeat that does not count.
pub(crate) async fn enrich_and_record_signal(
    indexer_db: &IndexerDb,
    cache: Option<&crate::recommendation::cache::RecCache>,
    nft_uuid: &Uuid,
    user_address: &str,
    interaction_type: InteractionType,
    source: &str,
    fallback_contract_type: &str,
    event: &BlockchainEvent,
) -> crate::error::Result<bool> {
    use crate::recommendation::preferences::TagEnrichmentStatus;

    let (contract_type, creator_addr, tags, enrichment) = match super::elixir_db::nft_metadata(indexer_db, nft_uuid).await {
        Ok(Some(m)) => (m.contract_type, m.creator_address, m.tags, TagEnrichmentStatus::Complete),
        _ => (
            fallback_contract_type.to_string(),
            String::new(),
            vec![],
            TagEnrichmentStatus::Degraded { reason: "NFT not yet indexed in Elixir DB".into() },
        ),
    };

    let recorded = record_interaction(
        indexer_db,
        InteractionEvent {
            user_address: user_address.to_string(),
            nft_id: nft_uuid.to_string(),
            interaction_type,
            view_duration_ms: None,
            source: Some(source.to_string()),
            nft_contract_type: Some(contract_type),
            nft_creator_address: if creator_addr.is_empty() { None } else { Some(creator_addr) },
            nft_tags: tags,
            tag_enrichment: enrichment,
            // NON-ATOMIC-RECORD-INTERACTION: pass a stable event_id so ON CONFLICT
            // (event_id) DO NOTHING in insert_interaction deduplicates Kafka redeliveries.
            // Combine tx_hash + event_type to stay unique when multiple event types share
            // a transaction (e.g. batch mints) — avoids false ON CONFLICT collisions.
            event_id: Some(format!("{}:{}", event.transaction_hash, event.event_type)),
            pct_played: None,
        },
        cache,
    )
    .await?;
    Ok(recorded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::ParsedEventData;
    use crate::recommendation::graph_client::test_support::CannedTransport;
    use crate::recommendation::graph_client::GraphClient;
    use std::sync::Arc;

    // Live (runs only with DATABASE_URL). The event is built from the parser's own type, so a key the handler reads and
    // the parser does not send fails here: that mismatch is what kept the other chain handlers from ever recording.
    #[tokio::test]
    async fn a_listing_the_parser_sends_reaches_the_graph() {
        let Ok(url) = std::env::var("DATABASE_URL") else { return };
        let pool = sqlx::PgPool::connect(&url).await.expect("connect");
        let work = Uuid::new_v4();
        let contract = format!("0x{}", &work.simple().to_string()[..30]);
        sqlx::query(
            "INSERT INTO nfts (id, token_id, contract_address, contract_type, creator_address, owner_address, inserted_at, updated_at) \
             VALUES ($1, 77, $2, 'art', '0xmaker', '0xmaker', NOW(), NOW())",
        )
        .bind(work)
        .bind(&contract)
        .execute(&pool)
        .await
        .expect("insert work");
        let (transport, log) = CannedTransport::new("");
        let dispatcher = EventDispatcher {
            indexer_db: IndexerDb::from_pool(pool.clone()),
            graph_sync: super::super::graph_sync::GraphSync::new(GraphClient::from_dyn_traversal(Arc::new(
                GraphClient::with_transport(transport),
            ))),
        };
        let sent = ParsedEventData::ListingUpdated {
            original_token_id: "77".into(),
            price: "2500000000000000000".into(),
            max_copies: "5".into(),
            timestamp: "1".into(),
        };

        let done = dispatcher
            .dispatch(&BlockchainEvent {
                event_type: "ListingUpdated".into(),
                contract_address: contract,
                contract_type: "friends".into(),
                block_number: 1,
                transaction_hash: "0xaa".into(),
                log_index: 0,
                timestamp: 1,
                data: serde_json::to_value(sent).ok(),
            })
            .await;
        crate::recommendation::test_works::remove(&pool, &[work]).await;

        done.expect("dispatch");
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains(&format!("post:{work}")) && log.contains("price = 2.5, max_copies = 5"), "{log}");
    }
}
