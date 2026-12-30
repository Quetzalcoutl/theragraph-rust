use crate::recommendation::engine::RecommendationEngine;
use crate::recommendation::graph_client::GraphTraversal;
use crate::recommendation::graph_client::{nql, nql_read::{self, StaleEdge}};
use crate::recommendation::schema_consts::{EdgeKey, GraphVid};
use crate::recommendation::scoring::ScoredNft;
use chrono::{Duration as ChronoDuration, NaiveDateTime, Utc};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{error, info, instrument, warn};

/// Counts from one recommendation update pass.
pub struct UpdateStats {
    pub success_count: usize,
    pub total_count: usize,
}

/// Return addresses active in the last `active_since` window.
///
/// Falls back to `social_users LIMIT 100` when no interactions exist (fresh DB / seed).
/// Pure-ish: no side effects beyond the DB read; safe to call in tests with a seeded pool.
// RS-08: add span so the active-user DB query is visible in traces.
#[instrument(skip(pool), fields(active_since = %active_since))]
pub async fn select_active_users(pool: &PgPool, active_since: NaiveDateTime) -> Vec<String> {
    let mut active_users: Vec<String> = sqlx::query_scalar!(
        r#"
        SELECT DISTINCT liker_address as "address!" FROM likes WHERE timestamp > $1
        UNION
        SELECT DISTINCT commenter_address as "address!" FROM comments WHERE timestamp > $1
        UNION
        SELECT DISTINCT buyer_address as "address!" FROM purchases WHERE timestamp > $1
        UNION
        SELECT DISTINCT s.address as "address!"
        FROM follows f
        JOIN social_users s ON f.follower_id = s.id
        WHERE f.inserted_at > $1
        "#,
        active_since
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        warn!("Failed to fetch active users: {}, falling back to recent users", e);
        vec![]
    });

    active_users.truncate(5_000);

    if active_users.is_empty() {
        sqlx::query_scalar!("SELECT address FROM social_users LIMIT 100")
            .fetch_all(pool)
            .await
            .unwrap_or_default()
    } else {
        active_users
    }
}

/// Refresh one person: first what their friends did, then the feeds that are ranked with it.
///
/// The order matters. Ranking only reads friend signals from Redis, so feeds computed while the
/// graph reads were still running were ranked without them.
async fn update_user(
    engine: &RecommendationEngine,
    graph: &dyn GraphTraversal,
    user_address: &str,
) -> (
    anyhow::Result<Vec<ScoredNft>>,
    anyhow::Result<Vec<ScoredNft>>,
    anyhow::Result<()>,
    anyhow::Result<()>,
) {
    // Each read writes its answer to Redis. GraphTraversal impls are infallible (errors are
    // logged inside), so a graph that is down only means ranking without fresh signals.
    let (like, view, comment, purchase, share, bookmark, vid, style) = tokio::join!(
        graph.get_fof_recommendations(user_address),
        graph.get_view_event_fof_recommendations(user_address),
        graph.get_comment_fof_recommendations(user_address),
        graph.get_purchase_fof_recommendations(user_address),
        graph.get_shared_fof_recommendations(user_address),
        graph.get_bookmark_fof_recommendations(user_address),
        graph.get_vid_watch_fof_recommendations(user_address),
        // Companion chat signal: like the friend signals, ranking only reads its cached copy.
        graph.get_style_preferences(user_address),
    );
    tracing::debug!(
        fof_like_count = like.len(),
        fof_view_count = view.len(),
        fof_comment_count = comment.len(),
        fof_purchase_count = purchase.len(),
        fof_share_count = share.len(),
        fof_bookmark_count = bookmark.len(),
        fof_vid_count = vid.len(),
        style_prefs_count = style.len(),
        "friend signals refreshed for {user_address}",
    );

    // CC-002: the coalesced call, so concurrent updates of one person share one scoring pass.
    // The enhanced and genre warm-ups store for 70 minutes, to outlive the hour between runs;
    // the genre one does nothing for people without favourite genres.
    tokio::join!(
        engine.get_recommendations_coalesced(user_address, 50, None, true, &[]),
        engine.get_following_feed(user_address, 50, 0, None),
        engine.warmup_enhanced_feed(user_address),
        engine.warmup_genre_feed(user_address),
    )
}

/// Update recommendations for all active users.
///
/// Accepts a pre-built `Arc<RecommendationEngine>` so callers control construction
/// (pool, cache, graph_client) and tests can inject a lightweight engine without a
/// live PgPool. Accepts `Arc<dyn GraphTraversal>` separately because FoF pre-warm
/// calls go directly to the graph layer, bypassing the engine's scoring path.
///
/// Callers construct and pass both:
/// ```ignore
/// let engine = Arc::new(RecommendationEngine::new(pool.clone())
///     .with_cache(cache.clone())
///     .with_graph_client(gc.clone()));
/// update_all_recommendations(engine, gc).await?;
/// ```
// RS-08: add span so each update cycle appears in traces.
#[instrument(skip(engine, graph_client), err)]
pub async fn update_all_recommendations(
    engine: Arc<RecommendationEngine>,
    graph_client: Arc<dyn GraphTraversal>,
) -> anyhow::Result<()> {
    let active_since = (Utc::now() - ChronoDuration::days(7)).naive_utc();
    let users_to_update = select_active_users(engine.pool(), active_since).await;

    if users_to_update.is_empty() {
        info!("No users to update recommendations for.");
        return Ok(());
    }

    info!(
        "🔄 Updating recommendations for {} users...",
        users_to_update.len()
    );

    // Limit concurrency to 10 simultaneous updates to prevent DB saturation
    // (Alex Crichton / Niko Matsakis style: explicit concurrency control)
    const CONCURRENCY_LIMIT: usize = 10;

    // Use a JoinSet to manage concurrent tasks and collect results
    let mut set = tokio::task::JoinSet::new();
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(CONCURRENCY_LIMIT));

    let total_count = users_to_update.len();
    for user_address in users_to_update {
        let engine = engine.clone(); // RecommendationEngine is cheap to clone
        let graph_client = graph_client.clone();
        // Semaphore only closes during shutdown — treat as clean stop.
        let permit = match semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                warn!("Semaphore closed during recommendation update — stopping early");
                break;
            }
        };

        set.spawn(async move {
            let _permit = permit; // Hold permit until task completion

            let (rec_result, follow_result, enhanced_result, genre_result) =
                update_user(&engine, graph_client.as_ref(), &user_address).await;

            (user_address, rec_result, follow_result, enhanced_result, genre_result)
        });
    }

    let mut stats = UpdateStats { success_count: 0, total_count };

    // Process results as they finish (stream-like processing)
    while let Some(res) = set.join_next().await {
        match res {
            Ok((addr, rec_res, follow_res, enhanced_res, genre_res)) => {
                match rec_res {
                    Ok(_) => stats.success_count += 1,
                    Err(e) => warn!("Failed to generate recommendations for {}: {}", addr, e),
                }
                if let Err(e) = follow_res {
                    warn!("Failed to warmup following feed for {}: {}", addr, e);
                }
                if let Err(e) = enhanced_res {
                    warn!("Failed to warmup enhanced feed for {}: {}", addr, e);
                }
                if let Err(e) = genre_res {
                    warn!("Failed to warmup genre feed for {}: {}", addr, e);
                }
            }
            Err(e) => error!("Task join error: {}", e),
        }
    }

    info!(
        "✅ Recommendations updated for {}/{} users",
        stats.success_count,
        stats.total_count
    );

    // Prune stale recommended_to edges (older than 30 days).
    // Called here so pruning runs once per update cycle rather than on a separate timer.
    // prune_stale_recommended_to uses rec_to_computed_index (migration 11) which is a
    // LOOKUP ON — index-backed and fast at steady state.
    prune_stale_recommended_to(graph_client.as_ref(), 30)
        .await
        .unwrap_or_else(|e| warn!("prune_stale_recommended_to failed: {e}"));

    // Prune stale comments_on edges (older than 90 days).
    // comments_on grows ~N_comments/day unboundedly. 90-day window keeps enough
    // signal for FoF traversals while bounding edge count.
    // Requires comments_on_prune_idx from migration 19.
    prune_stale_comments_on(graph_client.as_ref(), 90)
        .await
        .unwrap_or_else(|e| warn!("prune_stale_comments_on failed: {e}"));

    Ok(())
}

/// Parse edge rows from nebula-console LOOKUP output.
///
/// The transport operates in interactive mode where each `;`-terminated statement
/// runs as a separate query. The `$var` compound-query pattern (where one statement
/// assigns `$stale = LOOKUP ...` and the next does `DELETE EDGE ... $stale.*`) does
/// NOT work in interactive mode — `$stale` is scoped to a single execute() call and
/// is invisible to the next statement.
///
/// Solution: two-phase approach — LOOKUP first (`write_stmt` accepts reads too), parse
/// the edge rows here, then issue DELETE EDGE with explicit vertex IDs.
///
/// The VIDs come back as text, so each endpoint is re-validated here (`GraphVid`: only the
/// id shapes our writers produce, console-quoted). A row with any other shape (a quote, a
/// `;`, an unknown prefix) was not written by us: it is skipped with a warning and never
/// reaches a statement.
///
/// Format expected (nebula-console table output):
/// ```text
/// +----------+----------+------+
/// | src      | dst      | rank |
/// +----------+----------+------+
/// | "user:0xabc..."  | "post:42"     | 0    |
/// +----------+----------+------+
/// Got 1 rows (time spent ...)
/// ```
fn parse_nebula_edge_rows(output: &str) -> Vec<EdgeKey> {
    let mut edges = Vec::with_capacity(512);
    let mut header_seen = false;
    let mut skipped = 0usize;

    for line in output.lines() {
        let line = line.trim();
        if line.starts_with('+') || line.is_empty() {
            continue;
        }
        if line.starts_with('|') {
            if !header_seen {
                header_seen = true;
                continue;
            }
            let mut cols = line.trim_matches('|').split('|').map(str::trim);
            let (src, dst, rank) = match (cols.next(), cols.next(), cols.next()) {
                (Some(s), Some(d), Some(r)) => (s, d, r.parse::<i64>().unwrap_or(0)),
                _ => continue,
            };
            if src.is_empty() || dst.is_empty() {
                continue;
            }
            match (GraphVid::parse_console_cell(src), GraphVid::parse_console_cell(dst)) {
                (Some(src), Some(dst)) => edges.push(EdgeKey { src, dst, rank }),
                _ => {
                    skipped += 1;
                    if skipped <= 3 {
                        let shown: String = line.chars().take(120).collect();
                        warn!("prune: skipping a LOOKUP row with an unexpected vertex id shape: {shown:?}");
                    }
                }
            }
        }
    }
    if skipped > 0 {
        warn!(skipped, "prune: LOOKUP rows skipped for unexpected vertex id shapes");
    }

    edges
}

fn cutoff_secs(older_than_days: u32) -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(older_than_days as u64 * 86_400)
}

/// Phase 1 LOOKUP, parse, phase 2 DELETE in 100-edge batches (keeps statement size bounded).
async fn prune_stale_edges(
    graph_client: &dyn GraphTraversal,
    which: StaleEdge,
    older_than_days: u32,
    op: &'static str,
) -> anyhow::Result<()> {
    let cutoff = cutoff_secs(older_than_days);

    let lookup_out = graph_client.write_stmt(&nql_read::stale_edges_lookup(which, cutoff)).await
        .map_err(|e| { error!("{op}: lookup failed: {e}"); e })?;

    let edges = parse_nebula_edge_rows(&lookup_out);

    if edges.is_empty() {
        info!(older_than_days, cutoff, "{op}: no stale edges");
        return Ok(());
    }

    info!(older_than_days, cutoff, count = edges.len(), "{op}: deleting stale edges");

    for chunk in edges.chunks(100) {
        if let Some(delete) = nql::delete_ranked_edges(which, chunk) {
            if let Err(e) = graph_client.write_stmt(&delete).await {
                error!("{op}: batch delete failed: {e}");
                return Err(e);
            }
        }
    }

    info!(older_than_days, cutoff, "{op}: completed");
    Ok(())
}

/// Delete stale `recommended_to` edges older than `older_than_days`.
///
/// Migration 11 (rec_to_computed_index) must be applied first or the LOOKUP scan
/// degrades to a full edge-type scan on large clusters.
///
/// Uses a two-phase approach (see `parse_nebula_edge_rows`) because nebula-console's
/// interactive mode isolates `$var` per statement — compound queries with `$var`
/// spanning statement boundaries always fail with -1009 "Missing yield clause".
///
/// Call from a periodic timer (recommended: daily). Default cutoff: 30 days.
#[instrument(skip(graph_client), fields(older_than_days))]
pub async fn prune_stale_recommended_to(
    graph_client: &dyn GraphTraversal,
    older_than_days: u32,
) -> anyhow::Result<()> {
    prune_stale_edges(graph_client, StaleEdge::RecommendedTo, older_than_days, "prune_stale_recommended_to").await
}

/// Delete stale `comments_on` edges older than `older_than_days`.
///
/// Requires `comments_on_prune_idx` (migration 19) — without it NebulaGraph
/// falls back to a full edge-type scan which is expensive at scale.
///
/// 90-day default keeps enough recency signal for FoF traversal while bounding
/// unbounded growth (~N_comments/day at steady state).
///
/// Same two-phase approach as `prune_stale_recommended_to` — see that function's
/// doc for why the `$var` compound-query pattern fails in interactive mode.
#[instrument(skip(graph_client), fields(older_than_days))]
pub async fn prune_stale_comments_on(
    graph_client: &dyn GraphTraversal,
    older_than_days: u32,
) -> anyhow::Result<()> {
    prune_stale_edges(graph_client, StaleEdge::CommentsOn, older_than_days, "prune_stale_comments_on").await
}

#[cfg(test)]
mod prune_statement_tests {
    //! Pins the exact nGQL the two prune jobs emit (LOOKUP then batched DELETE EDGE),
    //! so moving them onto typed builders cannot change a byte of it.
    use super::*;
    use crate::recommendation::graph_client::test_support::CannedTransport;
    use crate::recommendation::graph_client::GraphClient;

    const USER_A: &str = "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn table(rows: &[(String, String, i64)]) -> String {
        let mut s = String::from("+--+--+--+\n| src | dst | rank |\n+--+--+--+\n");
        for (a, b, r) in rows {
            s.push_str(&format!("| {a} | {b} | {r} |\n+--+--+--+\n"));
        }
        s.push_str(&format!("Got {} rows (time spent 1/2 us)\n", rows.len()));
        s
    }

    fn q(s: &str) -> String { format!("\"{s}\"") }

    /// Replace the (clock-dependent) cutoff number with `<CUTOFF>` after sanity-checking it.
    fn mask_cutoff(stmt: &str) -> String {
        let i = stmt.find("< ").expect("lookup has a cutoff") + 2;
        let j = i + stmt[i..].find(' ').unwrap();
        let n: u64 = stmt[i..j].parse().expect("cutoff is a number");
        assert!(n > 1_600_000_000, "cutoff looks like a unix time: {n}");
        format!("{}<CUTOFF>{}", &stmt[..i], &stmt[j..])
    }

    #[tokio::test]
    async fn golden_prune_recommended_to_lookup_then_delete() {
        let rows = vec![
            (q(USER_A), q("post:abc-1"), 0),
            (q(USER_A), q("post:def_2"), 7),
        ];
        let (t, log) = CannedTransport::new(&table(&rows));
        let gc = GraphClient::with_transport(t);
        prune_stale_recommended_to(&gc, 30).await.unwrap();
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(
            mask_cutoff(&log[0]),
            "USE theragraph; LOOKUP ON recommended_to WHERE recommended_to.computed_at < <CUTOFF> YIELD src(edge) AS src, dst(edge) AS dst, rank(edge) AS rank;"
        );
        assert_eq!(
            log[1],
            format!("USE theragraph; DELETE EDGE recommended_to \"{USER_A}\" -> \"post:abc-1\" @ 0, \"{USER_A}\" -> \"post:def_2\" @ 7;")
        );
    }

    #[tokio::test]
    async fn golden_prune_comments_on_lookup_then_delete() {
        let rows = vec![(q(USER_A), q("post:p1"), 1002855686531440931)];
        let (t, log) = CannedTransport::new(&table(&rows));
        let gc = GraphClient::with_transport(t);
        prune_stale_comments_on(&gc, 90).await.unwrap();
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(
            mask_cutoff(&log[0]),
            "USE theragraph; LOOKUP ON comments_on WHERE comments_on.commented_at < <CUTOFF> YIELD src(edge) AS src, dst(edge) AS dst, rank(edge) AS rank;"
        );
        assert_eq!(
            log[1],
            format!("USE theragraph; DELETE EDGE comments_on \"{USER_A}\" -> \"post:p1\" @ 1002855686531440931;")
        );
    }

    #[tokio::test]
    async fn golden_delete_batches_are_100_edges() {
        let rows: Vec<_> = (0..250).map(|i| (q(USER_A), q(&format!("post:p{i}")), 0)).collect();
        let (t, log) = CannedTransport::new(&table(&rows));
        let gc = GraphClient::with_transport(t);
        prune_stale_recommended_to(&gc, 30).await.unwrap();
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 4, "1 lookup + 3 delete batches");
        assert_eq!(log[1].matches(" -> ").count(), 100);
        assert_eq!(log[2].matches(" -> ").count(), 100);
        assert_eq!(log[3].matches(" -> ").count(), 50);
        assert!(log[3].ends_with("\"post:p249\" @ 0;"), "{}", log[3]);
    }

    #[tokio::test]
    async fn no_stale_rows_means_no_delete() {
        let (t, log) = CannedTransport::new(&table(&[]));
        let gc = GraphClient::with_transport(t);
        prune_stale_comments_on(&gc, 90).await.unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    /// Rows whose ids are not shapes our writers produce are skipped and emit NOTHING;
    /// the good rows around them still go out, byte-for-byte as before.
    #[tokio::test]
    async fn hostile_or_unknown_shape_rows_are_skipped_and_never_reach_a_statement() {
        let rows = vec![
            (q(USER_A), q("post:good-1"), 0),
            (format!("usr:x\" ; DROP SPACE theragraph; --\""), q("post:p"), 0), // quote break-out in src
            (q(USER_A), q("post:p\" -> \"x\"; DROP SPACE theragraph; --"), 0),  // ... and in dst
            ("usr:x\" ; DROP SPACE theragraph; --".to_string(), q("post:p"), 0),  // unquoted, hostile
            (q("other:abc"), q("post:p"), 0),                                     // unknown prefix
            (q("user:0xABC"), q("post:p"), 0),                                    // bad address
            (q(USER_A), q("post:good-2"), 3),
        ];
        let (t, log) = CannedTransport::new(&table(&rows));
        let gc = GraphClient::with_transport(t);
        prune_stale_recommended_to(&gc, 30).await.unwrap();
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(
            log[1],
            format!("USE theragraph; DELETE EDGE recommended_to \"{USER_A}\" -> \"post:good-1\" @ 0, \"{USER_A}\" -> \"post:good-2\" @ 3;")
        );
        assert!(!log[1].contains("DROP") && !log[1].contains("usr:") && !log[1].contains("other:"), "{}", log[1]);
    }

    #[tokio::test]
    async fn a_lookup_of_only_hostile_rows_issues_no_delete_at_all() {
        let rows = vec![(format!("usr:x\" ; DROP SPACE theragraph; --\""), q("post:p"), 0)];
        let (t, log) = CannedTransport::new(&table(&rows));
        let gc = GraphClient::with_transport(t);
        prune_stale_comments_on(&gc, 90).await.unwrap();
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 1, "only the LOOKUP ran: {log:?}");
    }
}

#[cfg(test)]
mod friend_signal_tests {
    use super::*;
    use crate::recommendation::cache::{CacheKey, RecCache, FOF_RECS_TTL};
    use crate::recommendation::graph_client::test_support::{CannedTransport, FailingTransport};
    use crate::recommendation::graph_client::{FofBucket, GraphClient};
    use crate::recommendation::recorder::purge_user_recommendation_caches;

    async fn live_cache() -> Option<(RecCache, redis::aio::MultiplexedConnection)> {
        let url = std::env::var("REDIS_URL").ok()?;
        let conn = redis::Client::open(url.as_str()).ok()?.get_multiplexed_async_connection().await.ok()?;
        Some((RecCache::connect(&url).await?, conn))
    }

    fn someone() -> String {
        format!("0x{}{}", uuid::Uuid::new_v4().simple(), &uuid::Uuid::new_v4().simple().to_string()[..8])
    }

    /// A graph that answers every friend read with this one work.
    fn friends_chose(work: &str, cache: &RecCache) -> GraphClient<CannedTransport> {
        let answer = format!("| post_id | score |\n| \"post:{work}\" | 9.0 |\n");
        GraphClient::with_transport(CannedTransport::new(&answer).0).with_cache(Some(cache.clone()))
    }

    // Live (runs only with REDIS_URL): the stored signals outlive the hour, so a run that found them
    // and stopped there would never refresh them.
    #[tokio::test]
    async fn every_run_replaces_the_stored_friend_signals_and_a_failed_one_keeps_them() {
        let Some((cache, mut conn)) = live_cache().await else { return };
        let who = someone();
        let stored = async || cache.get_fof_recs(FofBucket::Purchase, &who).await.expect("stored")[0].0.to_string();

        friends_chose("old", &cache).get_purchase_fof_recommendations(&who).await.unwrap();
        assert_eq!(stored().await, "old");
        friends_chose("new", &cache).get_purchase_fof_recommendations(&who).await.unwrap();
        assert_eq!(stored().await, "new", "the run answered from its own previous result");
        let down = GraphClient::with_transport(FailingTransport::always_fail()).with_cache(Some(cache.clone()));
        assert!(down.get_purchase_fof_recommendations(&who).await.is_err());
        assert_eq!(stored().await, "new", "a graph that is down must not wipe the last good answer");

        let key = CacheKey::fof_bucket(FofBucket::Purchase, &who);
        let ttl: i64 = redis::cmd("TTL").arg(&key).query_async(&mut conn).await.unwrap();
        cache.delete_fof_all(&who).await;
        assert!(ttl > 3600 && ttl <= FOF_RECS_TTL as i64, "must outlive the hourly run: {ttl}s");
    }

    // Live (runs only with DATABASE_URL and REDIS_URL, and only where there are works to rank): ONE run
    // with nothing stored beforehand already ranks with what friends did.
    #[tokio::test]
    async fn one_run_ranks_with_the_friend_signals_it_fetched() {
        let Ok(db) = std::env::var("DATABASE_URL") else { return };
        let Some((cache, _)) = live_cache().await else { return };
        let pool = PgPool::connect(&db).await.expect("connect");
        let engine = RecommendationEngine::new(pool.clone()).with_cache(Some(cache.clone()));
        let who = someone();

        let nobody = GraphClient::with_transport(CannedTransport::new("").0).with_cache(Some(cache.clone()));
        let before = update_user(&engine, &nobody, &who).await.0.unwrap();
        let picked = before.last().cloned();
        purge_user_recommendation_caches(&pool, Some(&cache), &who).await;
        cache.delete_fof_all(&who).await;
        let after = match &picked {
            Some(p) => update_user(&engine, &friends_chose(&p.nft_id, &cache), &who).await.0.unwrap(),
            None => Vec::new(),
        };
        purge_user_recommendation_caches(&pool, Some(&cache), &who).await;
        cache.delete_fof_all(&who).await;

        let Some(picked) = picked else { return };
        println!("{} works ranked", before.len());
        let now = after.iter().position(|w| w.nft_id == picked.nft_id).expect("still in the feed");
        assert!(after[now].score > picked.score + 0.1, "{} -> {}", picked.score, after[now].score);
        assert!(now < before.len() / 2, "was last of {}, now at {now}", before.len());
    }
}
