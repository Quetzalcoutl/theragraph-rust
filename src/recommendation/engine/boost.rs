//! FoF and topic-affinity boost helpers for the recommendation engine.
//!
//! Free functions here are shared by all three feed paths
//! (`get_enhanced_feed`, `get_recommendations`, `get_following_feed`)
//! and live in one place so any tuning change touches all three.

use std::sync::Arc;

use sqlx::PgPool;
use crate::recommendation::cache::{rec_dirty_debounce_secs, RecCache};
use crate::recommendation::graph_client::GraphTraversal;
use crate::recommendation::candidate_repository::{self as repo, CandidateNft};
use crate::recommendation::features::NftFeatures;
use crate::recommendation::scoring::{nan_safe_sort_desc, ScoredNft};

/// Companion (AiFriendz chat) style-preference boost weight.
/// A style mentioned in passing conversation is a real but weaker signal than
/// an explicit like/purchase (which is what drives tag_preferences directly) —
/// weighted at the same tier as a single FoF signal, not as strong as an
/// established, reinforced tag preference.
const STYLE_PREF_WEIGHT:  f32 = 0.10;

/// Declared genre-preference boost weight (`genre_preference` edges, up to 30
/// slugs — see `write_genre_preference_edges`). Same tier as
/// `STYLE_PREF_WEIGHT`: both are explicit, low-frequency-write preference
/// signals rather than derived-from-behavior FoF signals.
const GENRE_PREF_WEIGHT: f32 = 0.10;

// ── Boost application ─────────────────────────────────────────────────────────

/// Add what friends did, topic affinity, and the style and genre preferences to a scored list.
///
/// What friends did is one stored map per person: see `friends` for what counts and how much.
pub(crate) async fn apply_cache_boosts(
    scored: &mut Vec<ScoredNft>,
    cache: &RecCache,
    user_address: &str,
    graph: Option<&Arc<dyn GraphTraversal>>,
) {
    if let Some(friends) = cache.get_friend_scores(user_address).await.filter(|f| !f.is_empty()) {
        for s in scored.iter_mut() {
            if let Some(&b) = friends.get(s.nft_id.as_ref()) {
                s.score = (s.score + b).clamp(0.0, 1.0);
            }
        }
        nan_safe_sort_desc(scored);
    }

    // Topic affinity boost (+15% max) — board dwell signals written by Elixir.
    // EFF-007: collect Vec<&str> instead of Vec<String> — no per-tag heap allocs.
    let all_tags: Vec<&str> = {
        let mut seen = std::collections::HashSet::new();
        scored
            .iter()
            .flat_map(|s| s.tags.iter().map(|t| t.as_ref()))
            .filter(|t| seen.insert(*t))
            .collect()
    };
    if !all_tags.is_empty() {
        let affinity_map = cache.mget_topic_affinities(user_address, &all_tags).await;
        if !affinity_map.is_empty() {
            for s in scored.iter_mut() {
                let best = s
                    .tags
                    .iter()
                    .filter_map(|t| affinity_map.get(t.as_ref()))
                    .cloned()
                    .fold(0.0f32, f32::max);
                // Affinities are on a 0-10 scale; use > 0.0 so the signal fires for any
                // dwell-derived affinity, not just power users.
                if best > 0.0 {
                    s.score = (s.score + (best / 10.0).min(1.0) * 0.15).clamp(0.0, 1.0);
                }
            }
            nan_safe_sort_desc(scored);
        }
    }

    // Companion style-preference boost — chat-derived signal (see
    // graph_client::get_style_preferences), read-only here: this cache is
    // populated by the background update cycle (updater.rs), never traversed
    // live on the request path.
    let style_prefs = cache.get_style_preferences(user_address).await;
    if let Some(style_prefs) = style_prefs {
        if !style_prefs.is_empty() {
            let mut style_changed = false;
            for s in scored.iter_mut() {
                let best = s
                    .tags
                    .iter()
                    .filter_map(|t| style_prefs.get(t.as_ref()))
                    .cloned()
                    .fold(0.0f32, f32::max);
                if best > 0.0 {
                    s.score = (s.score + best.min(1.0) * STYLE_PREF_WEIGHT).clamp(0.0, 1.0);
                    style_changed = true;
                }
            }
            if style_changed {
                nan_safe_sort_desc(scored);
            }
        }
    }

    // Declared genre-preference boost (GENRE-01) — live Nebula read (self-cached
    // internally via Redis, see `GraphClient::get_genre_preferences`), not a
    // background pre-warm job: that is deliberately a separate, later pass.
    // Matches genre_preference slugs against `ScoredNft::tags` exactly the way
    // the style-preference block above matches style tags — genre now lives in
    // the same tag-slug namespace (see `event_processor::elixir_db::
    // process_enrichment` and `write_genre_preference_edges`), so no separate
    // genre-specific scoring path is needed.
    if let Some(graph) = graph {
        let genre_prefs = graph.get_genre_preferences(user_address).await;
        if !genre_prefs.is_empty() {
            let mut genre_changed = false;
            for s in scored.iter_mut() {
                let best = s
                    .tags
                    .iter()
                    .filter_map(|t| genre_prefs.get(t.as_ref()))
                    .cloned()
                    .fold(0.0f32, f32::max);
                if best > 0.0 {
                    s.score = (s.score + best.min(1.0) * GENRE_PREF_WEIGHT).clamp(0.0, 1.0);
                    genre_changed = true;
                }
            }
            if genre_changed {
                nan_safe_sort_desc(scored);
            }
        }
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
    use crate::recommendation::scoring::RecommendationReason;
    use crate::token_id::TokenId;

    fn work(id: &str, score: f32) -> ScoredNft {
        ScoredNft {
            nft_id: id.into(),
            token_id: TokenId::from(1u64),
            contract_address: "0xc".into(),
            score,
            reason: RecommendationReason::Discovery,
            contract_type: "art".into(),
            creator_address: "0xa".into(),
            tags: Box::new([]),
        }
    }

    // Live (runs only with REDIS_URL): the whole way from the graph's answer, through the cache, to the
    // feed. The graph says `post:<id>` and the feed `<id>`; when they do not meet, friends change nothing.
    #[tokio::test]
    async fn a_work_a_friend_bought_rises_in_the_feed() {
        let Ok(redis_url) = std::env::var("REDIS_URL") else { return };
        let Some(cache) = RecCache::connect(&redis_url).await else { return };
        let addr = format!("0x{}{}", uuid::Uuid::new_v4().simple(), &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let (bought, other) = (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string());

        let answer = format!("| friend | work | kind | at | secs |\n| \"user:0x1\" | \"post:{bought}\" | \"purchases\" | __NULL__ | __NULL__ |\n");
        let graph = GraphClient::with_transport(CannedTransport::new(&answer).0).with_cache(Some(cache.clone()));
        graph.refresh_friend_scores(&addr).await.unwrap();

        let mut feed = vec![work(&other, 0.50), work(&bought, 0.45)];
        apply_cache_boosts(&mut feed, &cache, &addr, None).await;
        cache.delete_friend_scores(&addr).await;

        assert_eq!(feed[0].nft_id.as_ref(), bought, "the friend's purchase did not lift the work");
        assert!((feed[0].score - 0.525).abs() < 1e-5 && feed[1].score == 0.50, "{} / {}", feed[0].score, feed[1].score);
    }
}
