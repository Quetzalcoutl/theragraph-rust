//! What a feed needs from the caches around ranking: the viewer's signals, the works they turned
//! down, and the stored feeds. No score is decided here (see `scoring`).

use std::sync::Arc;

use sqlx::PgPool;
use crate::recommendation::cache::{rec_dirty_debounce_secs, RecCache};
use crate::recommendation::graph_client::GraphTraversal;
use crate::recommendation::candidate_repository::{self as repo, CandidateNft};
use crate::recommendation::features::NftFeatures;
use crate::recommendation::scoring::{compute_session_boost_maps, ScoredNft, Signals};

/// Everything known that can lift these candidates for this person, read in one go.
///
/// What friends did and the companion styles are filled by the hourly update job and only read
/// here. A signal that is missing or unreadable is an empty map and adds nothing.
pub(crate) async fn load_signals(
    cache: &RecCache,
    graph: Option<&Arc<dyn GraphTraversal>>,
    user_address: &str,
    candidates: &[(CandidateNft, Option<NftFeatures>)],
) -> Signals {
    let tags: Vec<&str> = candidates
        .iter()
        .filter_map(|(_, features)| features.as_ref())
        .flat_map(|f| f.tags.iter().map(|t| t.as_ref()))
        .collect::<std::collections::HashSet<&str>>()
        .into_iter()
        .collect();
    let (friends, topics, styles, genres, session) = tokio::join!(
        cache.get_friend_scores(user_address),
        cache.mget_topic_affinities(user_address, &tags),
        cache.get_style_preferences(user_address),
        async {
            match graph {
                Some(graph) => graph.get_genre_preferences(user_address).await,
                None => Default::default(),
            }
        },
        cache.get_session_signals(user_address),
    );
    let (session_tags, session_creators) = compute_session_boost_maps(&session, chrono::Utc::now().timestamp());
    Signals {
        friends: friends.unwrap_or_default(),
        topics,
        styles: styles.unwrap_or_default(),
        genres,
        session_tags,
        session_creators,
    }
}

/// A-03: Remove candidates the user has permanently rejected.
///
/// Pure synchronous filter — `not_interested_ids` is pre-fetched by the caller.
/// id-less (malformed) rows are dropped unconditionally.
pub(crate) fn filter_not_interested(
    candidates: Vec<(CandidateNft, Option<NftFeatures>)>,
    not_interested_ids: &std::collections::HashSet<Box<str>>,
) -> Vec<(CandidateNft, Option<NftFeatures>)> {
    if not_interested_ids.is_empty() {
        return candidates;
    }
    candidates
        .into_iter()
        .filter(|(nft, _)| {
            nft.id
                .as_deref()
                .map(|id| !not_interested_ids.contains(id))
                .unwrap_or(false)
        })
        .collect()
}

// ── Cache read/write free functions ───────────────────────────────────────────
//
// Extracted from engine methods so they can be captured as closures by
// StampedeCoalescer::run() — closures cannot borrow `self` directly.

/// Read Redis then PG. Returns `Ok(None)` on miss OR transient DB error (BUG-002).
pub(crate) async fn try_get_cached_free(
    cache: Option<&RecCache>,
    pool: &PgPool,
    user_address: &str,
    feed_type: &str,
) -> anyhow::Result<Option<Vec<ScoredNft>>> {
    if let Some(c) = cache {
        // Dirty-plus-debounce (cache/dirty.rs): an interaction only MARKS this person's feed dirty. The first read
        // after the mark is `rec_dirty_debounce_secs()` old purges both cache tiers and reports a miss, so ONE
        // recompute covers the whole burst; until then the cached feed is served. Debounce 0 = the legacy mode,
        // where interactions purge at once and there is never a mark to look for.
        let debounce = rec_dirty_debounce_secs();
        if debounce > 0 && c.take_recs_dirty_if_due(user_address, debounce).await {
            crate::recommendation::recorder::purge_user_recommendation_caches(pool, Some(c), user_address).await;
            metrics::counter!("rec_dirty_recompute_total").increment(1);
            return Ok(None);
        }
        if let Some(cached) = c
            .get_recommendations::<Vec<ScoredNft>>(user_address, feed_type)
            .await
        {
            return Ok(Some(cached));
        }
    }
    match repo::get_cached_recommendations_pg(pool, user_address, feed_type).await {
        Ok(result) => Ok(result),
        Err(e) => {
            tracing::warn!(user_address, feed_type, "PG cache read failed — treating as miss: {e}");
            metrics::counter!("rec_pg_cache_read_failures_total").increment(1);
            Ok(None)
        }
    }
}

/// Write PG first (durable), then Redis (fast). On PG failure purge Redis (BUG-003).
pub(crate) async fn write_to_caches_free(
    cache: Option<&RecCache>,
    pool: &PgPool,
    user_address: &str,
    feed_type: &str,
    items: &[ScoredNft],
    ttl_minutes: i64,
) {
    let pg_ok = match repo::cache_recommendations_pg(pool, user_address, feed_type, items, ttl_minutes).await {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(user_address, feed_type, "PG cache write failed: {e}");
            metrics::counter!("rec_pg_cache_write_failures_total").increment(1);
            false
        }
    };

    if let Some(c) = cache {
        if pg_ok {
            c.set_recommendations(user_address, feed_type, items).await;
        } else {
            c.delete_recommendations(user_address).await;
            metrics::counter!("rec_redis_cache_write_skipped_total").increment(1);
        }
    }
}

#[cfg(test)]
mod dirty_read_tests {
    use super::*;
    use crate::recommendation::cache::CacheKey;
    use crate::recommendation::schema_consts::FEED_TYPE_PERSONALIZED;

    // Live (runs only with DATABASE_URL and REDIS_URL, like the other database and cache tests): an interaction only
    // marks the feed dirty; a read serves the cached feed until the mark is old enough, then purges and misses ONCE.
    #[tokio::test]
    async fn a_due_dirty_mark_purges_and_misses_once_while_a_fresh_one_still_serves_the_cache() {
        let (Ok(database_url), Ok(redis_url)) = (std::env::var("DATABASE_URL"), std::env::var("REDIS_URL")) else { return };
        if rec_dirty_debounce_secs() == 0 {
            return; // legacy mode: interactions purge at once and there is no mark to read
        }
        let pool = PgPool::connect(&database_url).await.expect("connect");
        let Some(cache) = RecCache::connect(&redis_url).await else { return };
        let addr = format!("0xdirtyread{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
        let marker = CacheKey::rec_dirty(&addr);

        // A cached (empty) feed stands for a computed one.
        cache.set_recommendations(&addr, FEED_TYPE_PERSONALIZED, &Vec::<ScoredNft>::new()).await;

        // No mark: served from the cache.
        let hit = try_get_cached_free(Some(&cache), &pool, &addr, FEED_TYPE_PERSONALIZED).await.unwrap();
        assert!(hit.is_some(), "no dirty mark: the cached feed is served");

        // A burst of interactions marks it dirty (the first mark wins); inside the debounce it is still served.
        for _ in 0..5 {
            cache.mark_recs_dirty(&addr).await;
        }
        let hit = try_get_cached_free(Some(&cache), &pool, &addr, FEED_TYPE_PERSONALIZED).await.unwrap();
        assert!(hit.is_some(), "a fresh mark is inside the debounce: still served, no recompute per event");

        // Age the mark past the debounce (write an old time directly), then read: ONE purge and miss.
        let client = redis::Client::open(redis_url.as_str()).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let old = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
        let _: () = redis::cmd("SET").arg(&marker).arg(old).arg("EX").arg(60).query_async(&mut conn).await.unwrap();

        let miss = try_get_cached_free(Some(&cache), &pool, &addr, FEED_TYPE_PERSONALIZED).await.unwrap();
        assert!(miss.is_none(), "a due mark purges both tiers and reports a miss: the feed is recomputed");
        let gone: Option<String> = redis::cmd("GET").arg(&marker).query_async(&mut conn).await.unwrap();
        assert!(gone.is_none(), "the mark is taken: one recompute per burst");
        let again = try_get_cached_free(Some(&cache), &pool, &addr, FEED_TYPE_PERSONALIZED).await.unwrap();
        assert!(again.is_none(), "the cache really was purged (and nothing re-marks it)");
    }
}

#[cfg(test)]
mod friend_boost_tests {
    use super::*;
    use crate::recommendation::graph_client::test_support::CannedTransport;
    use crate::recommendation::graph_client::GraphClient;

    // Live (runs only with REDIS_URL): from the graph's answer, through the cache, to the signals a
    // feed is ranked with. The graph says `post:<id>` and the feed `<id>`; when they do not meet,
    // friends change nothing.
    #[tokio::test]
    async fn what_a_friend_bought_reaches_the_signals_under_the_id_the_feed_uses() {
        let Ok(redis_url) = std::env::var("REDIS_URL") else { return };
        let Some(cache) = RecCache::connect(&redis_url).await else { return };
        let addr = format!("0x{}{}", uuid::Uuid::new_v4().simple(), &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let bought = uuid::Uuid::new_v4().to_string();

        let answer = format!("| friend | work | kind | at | secs |\n| \"user:0x1\" | \"post:{bought}\" | \"purchases\" | __NULL__ | __NULL__ |\n");
        let graph = GraphClient::with_transport(CannedTransport::new(&answer).0).with_cache(Some(cache.clone()));
        graph.refresh_friend_scores(&addr).await.unwrap();
        let signals = load_signals(&cache, None, &addr, &[]).await;
        cache.delete_friend_scores(&addr).await;

        assert_eq!(signals.friends.len(), 1);
        assert!((signals.friends[bought.as_str()] - 0.075).abs() < 1e-6, "{:?}", signals.friends);
    }
}
