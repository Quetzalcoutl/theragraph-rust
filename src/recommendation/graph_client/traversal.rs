use anyhow::Result;
use std::collections::{HashMap, HashSet};
use tracing::{debug, error, warn};

use super::{nql_read, GraphClient, GraphTransport, FofBucket, Stmt};
use crate::recommendation::cache::RecCache;
use crate::recommendation::follow_suggestions::{self, rank_suggestions, RankedSuggestion, SuggestionSignals};
use crate::recommendation::graph_transport::parse_nebula_table;
use crate::recommendation::schema_consts::{
    PostId, ValidAddr, EDGE_GENRE_PREFERENCE, EDGE_STYLE_PREFERENCE,
    EDGE_PURCHASES, EDGE_COMMENTS_ON, EDGE_BOOKMARKED, EDGE_SHARED, EDGE_VID_WATCH,
    PROP_COMMENTED_AT, PROP_PURCHASED_AT, PROP_SHARED_AT, PROP_BOOKMARKED_AT, PROP_WATCHED_AT,
};

const COUNT_EXTRA_AGG: &str = "        count($-.f_vid) AS interaction_count,\n";
const COUNT_SCORE_EXPR: &str = "toFloat($-.interaction_count) * toFloat($-.friend_count)";

/// Score formula variants for `fof_traverse_simple`.
enum FofSimpleScore {
    /// score = friend_count × multiplier × exp(-age/hl)
    Weighted(f64),
    /// score = interaction_count × friend_count × exp(-age/hl)
    /// (comment-style: interaction_count = count of edge rows, friend_count = count of distinct friends)
    CountWeighted,
}

/// Configuration for the parameterised simple-score FoF helper.
struct FofSimpleConfig {
    fn_name:   &'static str,
    edge_type: &'static str,
    ts_prop:   &'static str,
    ts_alias:  &'static str,
    half_life: f64,
    score:     FofSimpleScore,
    bucket:    FofBucket,
}

/// Build the per-user nGQL body for `recommended_to` edges (no `USE` statement).
///
/// Returns `None` when the address is invalid or no NFT IDs pass validation —
/// callers must skip those users rather than emitting an empty body.
///
/// P3-04: one user-vertex INSERT outside the loop.
/// P3-05: pre-allocated String with capacity estimate (130 + N×540 bytes).
/// Min-max normalisation is applied per-user so relative ranking is preserved.
fn build_recommended_to_body(user_address: &str, served: &[(Box<str>, f32)]) -> Option<nql_read::Script> {
    // VID-CASE-001: normalise before validating (EIP-55 checksummed → accepted).
    let user = ValidAddr::normalizing(user_address)?;
    if served.is_empty() {
        return None;
    }
    let mut buf = nql_read::Script::with_capacity(130 + served.len() * 540);
    buf.push(nql_read::recommended_to_user_vertex(&user));

    // Min-max normalize scores within this batch so the recommended_to edge
    // preserves relative ranking. Clamping to [0,1] would flatten the top ~20-30%
    // of scores to 1.0 (since FoF scores >> 1.0 are common), destroying the
    // differentiation needed by the feedback loop to learn which rank drove engagement.
    let max_score = served.iter().map(|(_, s)| *s).fold(f32::MIN, f32::max);
    let min_score = served.iter().map(|(_, s)| *s).fold(f32::MAX, f32::min);
    let score_range = max_score - min_score;

    let mut has_valid = false;
    for (nft_id, score) in served {
        let Some(post) = PostId::parse(nft_id) else { continue };
        has_valid = true;
        // When all items share the same score (common after FoF clamping), store 1.0
        // rather than 0.0 (what EPSILON division would produce). 0.0 tells the
        // feedback loop "lowest quality ever shown", corrupting future ranking.
        let sc = if score_range < f32::EPSILON {
            1.0f32
        } else {
            ((score - min_score) / score_range).clamp(0.0, 1.0)
        };
        // F01: INSERT VERTEX IF NOT EXISTS — never overwrites real user/post data.
        // F02: Split into INSERT (new edges, served=false) + conditional UPDATE
        // (existing edges, score/time only, WHEN served==false).
        buf.push(nql_read::recommended_to_item(&user, &post, sc));
    }

    if has_valid { Some(buf) } else { None }
}

/// Normalize `raw` to lowercase hex, then validate with `is_safe_address`.
///
/// Every traversal method needs this exact 3-step preamble (S30-09 fix).
/// Returns the validated address on success, bails with a contextual message on failure.
fn checked_address(raw: &str, fn_name: &str) -> anyhow::Result<ValidAddr> {
    ValidAddr::normalizing(raw).ok_or_else(|| {
        anyhow::anyhow!("{fn_name}: invalid address: {}", raw)
    })
}

impl<T: GraphTransport> GraphClient<T> {
    // ── FoF traversal helpers ─────────────────────────────────────────────────

    /// Cache-aside, the one shape every cached traversal read has: ask the cache; a hit is
    /// returned as it is (`from_cache` turns what the cache holds into the return type) and
    /// never touches Nebula or the read circuit breaker; a miss runs `fetch`, and a successful
    /// result is written back with `write`. No cache configured, a cache miss and a cache that
    /// cannot decode its entry (it answers `None`) all fall through to `fetch`; a failed
    /// `fetch` is returned as it is and nothing is written.
    pub(super) async fn cache_aside<C, R>(
        &self,
        read: impl AsyncFnOnce(&RecCache) -> Option<C>,
        from_cache: impl FnOnce(C) -> R,
        fetch: impl AsyncFnOnce() -> Result<R>,
        write: impl AsyncFnOnce(&RecCache, &R),
    ) -> Result<R> {
        if let Some(ref cache) = self.cache {
            if let Some(hit) = read(cache).await {
                return Ok(from_cache(hit));
            }
        }
        let result = fetch().await?;
        if let Some(ref cache) = self.cache {
            write(cache, &result).await;
        }
        Ok(result)
    }

    /// Scaffold shared by the three FoF methods: cache-aside over the per-user bucket slot,
    /// the nGQL query as the miss path, `parse_nebula_table` as the parse.
    ///
    /// Each public method validates and normalises `user_address`, builds its
    /// specific nGQL query, then delegates here.
    pub(super) async fn fof_traverse(
        &self,
        user_address: &str,
        query: &Stmt,
        bucket: FofBucket,
    ) -> Result<Vec<(String, f64)>> {
        self.cache_aside(
            async |cache| cache.get_fof_recs(bucket, user_address).await,
            |results| {
                debug!("FoF cache HIT for {}", user_address);
                metrics::counter!("nebula_fof_cache_hits_total").increment(1);
                // Upcast f32→f64: Redis stores f32 (half the JSON bytes); public API
                // returns f64 for the updater pre-warm path. Engine reads f32 directly
                // via cache.get_fof_recs() and never calls fof_traverse.
                results.into_vec().into_iter().map(|(k, v)| (k.into(), v as f64)).collect()
            },
            async || {
                // The per-user FoF slot is the only cache: delete_fof_all clears it on
                // follow/unfollow, so the miss path always asks Nebula afresh.
                let output = self.execute_query(query).await?;
                // The graph names a work `post:<id>`; everything that reads these scores (the
                // cache, the feed's boost) knows it as `<id>`.
                Ok(parse_nebula_table(&output, 1, 2)
                    .into_iter()
                    .filter_map(|(vid, score)| vid.strip_prefix("post:").map(|id| (id.to_owned(), score)))
                    .collect::<Vec<_>>())
            },
            async |cache, results| cache.set_fof_recs(bucket, user_address, results).await,
        )
        .await
    }

    /// ByteGraph FoF traversal — friends-of-friends who liked the same content.
    ///
    /// Changji Li / Hongzhi Chen pattern: multi-hop walk + temporal decay scoring.
    /// Score = (fof_count × 2 + friend_count × 1.5) × avg_engagement × exp(-age_days/7)
    ///
    /// Per-signal exponential decay: likes use a 7-day half-life. A like from 7 days ago
    /// retains e^(-1) ≈ 37% signal weight; harmonic decay gave ~12.5% by comparison,
    /// making the like queue fade too fast. ByteDance/TikTok tuning: purchases 30d,
    /// likes 7d, views 3d, comments 14d — each matched to the real-world shelf life
    /// of that intent signal.
    pub async fn get_fof_recommendations(&self, user_address: &str) -> Result<Vec<(String, f64)>> {
        let user = checked_address(user_address, "get_fof_recommendations")?;
        let user_address = user.as_str();

        // P3-03: collapse (fof, f) pairs → (fof, friend_count) BEFORE the LIMIT.
        // The old query carried pairs across LIMIT 1000, so a popular fof reached by
        // 10 friends consumed 10 slots and crowded out other fof vertices entirely.
        // avg(l.weight) over the truncated set was then biased toward fof with many friends.
        // Now LIMIT 1000 is on unique fof vertices; friend_count is pre-aggregated.
        // FOF-GO-001: replaced 3-hop MATCH with GO FROM pipe chain.
        // MATCH invokes the property-index planner on every hop even when the
        // source VID is fully known.  GO FROM uses a direct VID-indexed edge
        // scan and is 3-5× faster for known-VID traversals (Vesoft benchmark).
        // friend_count survives the third hop via the $- carry-through pattern.
        // Note: purchase likes (reaction_type="purchase") are excluded here via
        // WHERE != "purchase" to prevent double-counting with get_purchase_fof_recommendations.
        // Migration 15 writes purchases to both `likes` (with reaction_type="purchase")
        // and the dedicated `purchases` edge type. Without this filter, a purchase is
        // boosted once by get_fof_recommendations and again by get_purchase_fof_recommendations,
        // producing ~2× the intended purchase weight in apply_cache_boosts.
        // Long-term: backfill + delete reaction_type="purchase" rows from `likes`.
        let query = nql_read::fof_follow_like(&user);

        self.fof_traverse(user_address, &query, FofBucket::FollowLike).await
    }

    /// Dwell-weighted FoF — traverses view_event edges instead of likes.
    ///
    /// Content your friends watched for a long time is a stronger signal than
    /// a like (which takes one tap). Score weights dwell time exponentially:
    /// 30s view > 10 quick likes in terms of prediction quality.
    ///
    /// 3-day exponential half-life: views are ephemeral — content you watched
    /// three days ago is no longer in active consideration. ByteGraph signal
    /// shelf life: view=3d is the shortest decay, matched to session-length browsing.
    pub async fn get_view_event_fof_recommendations(
        &self,
        user_address: &str,
    ) -> Result<Vec<(String, f64)>> {
        let user = checked_address(user_address, "get_view_event_fof_recommendations")?;
        let user_address = user.as_str();

        // FOF-GO-002: replaced 2-hop MATCH with GO FROM pipe chain.
        // NOTE: GO WHERE on edge properties is evaluated at graphd, NOT storaged.
        // view_event_duration_idx (migration 06) is only consumed by LOOKUP ON,
        // not by GO FROM — storaged deserializes and ships all edges to graphd,
        // which then applies the WHERE filter. The filter still reduces result set
        // size for downstream stages, but does not avoid edge deserialization.
        let query = nql_read::fof_view_event(&user);

        self.fof_traverse(user_address, &query, FofBucket::ViewEvent).await
    }

    /// Follow suggestions from the VIEWER'S OWN graph (design and scoring: see
    /// `recommendation::follow_suggestions`). One `follows_of` read (the exclusion set; failing
    /// it fails the call, because suggesting someone already followed is a visible bug) plus six
    /// independent signal reads run concurrently; a failed signal read is logged and counts as
    /// no evidence from that signal. No evidence at all gives an empty list, never a fallback.
    /// `viewing_creator` is optional: when given, that creator's audience is ONE boost signal
    /// and the creator is excluded from the result.
    pub async fn get_viewer_suggestions(
        &self,
        viewer_address: &str,
        viewing_creator: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RankedSuggestion>> {
        let viewer = checked_address(viewer_address, "get_viewer_suggestions")?;
        let creator = match viewing_creator {
            Some(c) => Some(checked_address(c, "get_viewer_suggestions")?),
            None => None,
        };
        let safe_limit = limit.min(follow_suggestions::MAX_RESULTS);

        // NEBULA-005: uncached, so the exclusion set reflects the current follow graph.
        let following_out = self.execute_query(&nql_read::follows_of(&viewer)).await?;
        let already_following: HashSet<String> = follow_suggestions::parse_vid_column(&following_out);

        let q_fof = nql_read::suggest_followed_by_follows(&viewer);
        let q_eng = nql_read::suggest_engaged_by_follows(&viewer);
        let q_fol = nql_read::suggest_followers_of_viewer(&viewer);
        let q_you = nql_read::suggest_viewer_engaged(&viewer);
        let q_sty = nql_read::suggest_shared_interests(&viewer, EDGE_STYLE_PREFERENCE);
        let q_gen = nql_read::suggest_shared_interests(&viewer, EDGE_GENRE_PREFERENCE);
        let q_aud = creator.as_ref().map(nql_read::creator_audience_follows);

        let (fof, eng, fol, you, sty, gen, aud) = tokio::join!(
            self.signal_rows(&q_fof, "followed_by_follows"),
            self.signal_rows(&q_eng, "engaged_by_follows"),
            self.signal_rows(&q_fol, "follows_you"),
            self.signal_rows(&q_you, "you_engaged"),
            self.signal_rows(&q_sty, "style_interests"),
            self.signal_rows(&q_gen, "genre_interests"),
            async {
                match &q_aud {
                    Some(q) => self.signal_rows(q, "audience").await,
                    None => Vec::new(),
                }
            },
        );
        let mut shared_interests = sty;
        shared_interests.extend(gen);

        let signals = SuggestionSignals {
            viewer_vid: viewer.vid(),
            viewing_creator_vid: creator.as_ref().map(|c| c.vid()),
            already_following,
            followed_by_follows: fof,
            engaged_by_follows: eng,
            follows_you: fol,
            you_engaged: you,
            shared_interests,
            audience_follows: aud,
        };
        Ok(rank_suggestions(&signals, safe_limit))
    }

    /// One `(cand, n)` signal table; a failed read is no evidence, not an error.
    async fn signal_rows(&self, q: &Stmt, signal: &'static str) -> Vec<(String, f64)> {
        match self.execute_query(q).await {
            Ok(out) => parse_nebula_table(&out, 1, 2),
            Err(e) => {
                warn!(signal, "follow-suggestion signal read failed: {e}");
                Vec::new()
            }
        }
    }

    /// Parameterised scaffold shared by comment/purchase/share/bookmark FoF methods.
    ///
    /// All four follow the same pipe structure:
    ///   follows LIMIT 200 → signal_edge LIMIT 5000 → GROUP BY → score → ORDER LIMIT 50
    ///
    /// Score formula is determined by `FofSimpleScore`:
    ///   Weighted(m)    → friend_count × m × exp(-age/hl)
    ///   CountWeighted  → interaction_count × friend_count × exp(-age/hl)
    async fn fof_traverse_simple(
        &self,
        user_address: &str,
        cfg: FofSimpleConfig,
    ) -> Result<Vec<(String, f64)>> {
        let user = checked_address(user_address, cfg.fn_name)?;
        let addr = user.as_str();

        // Deferred binding holds the heap-allocated String for the Weighted branch;
        // CountWeighted borrows static consts — zero intermediate allocation.
        let weighted_score_buf;
        let (extra_agg, score_expr): (&str, &str) = match cfg.score {
            FofSimpleScore::Weighted(m) => {
                weighted_score_buf = format!("toFloat($-.friend_count) * {m}");
                ("", &weighted_score_buf)
            }
            FofSimpleScore::CountWeighted => (COUNT_EXTRA_AGG, COUNT_SCORE_EXPR),
        };

        let query = nql_read::fof_simple(&user, cfg.edge_type, cfg.ts_prop, cfg.ts_alias, cfg.half_life, extra_agg, score_expr);

        self.fof_traverse(addr, &query, cfg.bucket).await
    }

    /// Comment-weighted FoF. Score = comment_count × friend_count × exp(-age/14d).
    ///
    /// 14-day half-life: composing text is deliberate engagement — decays slower than
    /// a passive view (3d) or single-tap like (7d).
    /// MIGRATION note: FOF-GO-003 replaced 2-hop MATCH with GO FROM pipe — ~1.2 MB
    /// fewer intermediate bytes per query at the 5000-edge limit.
    pub async fn get_comment_fof_recommendations(&self, user_address: &str) -> Result<Vec<(String, f64)>> {
        self.fof_traverse_simple(user_address, FofSimpleConfig {
            fn_name:   "get_comment_fof_recommendations",
            edge_type: EDGE_COMMENTS_ON,
            ts_prop:   PROP_COMMENTED_AT,
            ts_alias:  "commented_at",
            half_life: 14.0,
            score:     FofSimpleScore::CountWeighted,
            bucket:    FofBucket::Comment,
        }).await
    }

    /// Purchase-weighted FoF. Score = friend_count × 3.0 × exp(-age/30d).
    ///
    /// 30-day half-life: ownership persists. 3× multiplier: a friend purchase
    /// outweighs a like 3× in prediction quality.
    /// MIGRATION 15: uses dedicated `purchases` edge — no WHERE clause over likes.
    /// BACKFILL: pre-migration purchases in `likes` (reaction_type="purchase") are
    /// not returned here; run theragraph-nebula/init/15-add-purchases-edge.ngql.
    pub async fn get_purchase_fof_recommendations(&self, user_address: &str) -> Result<Vec<(String, f64)>> {
        self.fof_traverse_simple(user_address, FofSimpleConfig {
            fn_name:   "get_purchase_fof_recommendations",
            edge_type: EDGE_PURCHASES,
            ts_prop:   PROP_PURCHASED_AT,
            ts_alias:  "purchased_at",
            half_life: 30.0,
            score:     FofSimpleScore::Weighted(3.0),
            bucket:    FofBucket::Purchase,
        }).await
    }

    /// Share-weighted FoF. Score = friend_count × 1.5 × exp(-age/15d).
    ///
    /// 15d half-life: shares persist in social context longer than a like but
    /// lose relevance faster than economic commitment (purchase 30d).
    pub async fn get_shared_fof_recommendations(&self, user_address: &str) -> Result<Vec<(String, f64)>> {
        self.fof_traverse_simple(user_address, FofSimpleConfig {
            fn_name:   "get_shared_fof_recommendations",
            edge_type: EDGE_SHARED,
            ts_prop:   PROP_SHARED_AT,
            ts_alias:  "shared_at",
            half_life: 15.0,
            score:     FofSimpleScore::Weighted(1.5),
            bucket:    FofBucket::Share,
        }).await
    }

    /// Bookmark-weighted FoF. Score = friend_count × 1.2 × exp(-age/10d).
    ///
    /// 10d half-life: saved content loses relevance faster than shares as the
    /// feed evolves. 1.2× above view/comment, below share (1.5×).
    pub async fn get_bookmark_fof_recommendations(&self, user_address: &str) -> Result<Vec<(String, f64)>> {
        self.fof_traverse_simple(user_address, FofSimpleConfig {
            fn_name:   "get_bookmark_fof_recommendations",
            edge_type: EDGE_BOOKMARKED,
            ts_prop:   PROP_BOOKMARKED_AT,
            ts_alias:  "bookmarked_at",
            half_life: 10.0,
            score:     FofSimpleScore::Weighted(1.2),
            bucket:    FofBucket::Bookmark,
        }).await
    }

    /// Vid-watch FoF. Score = friend_count × 2.0 × exp(-age/14d).
    ///
    /// 14-day half-life: video completion is deliberate intent — decays slower than
    /// a like (7d) but faster than a purchase (30d). 2.0× multiplier: a friend
    /// who watched a vid is a stronger signal than a view_event (1.0×) because
    /// `vid_watch` only fires on intentional playback, not feed scroll-past.
    /// pct_played + rewatch_count (stored on the edge) are not yet folded into the
    /// FoF score here — they weight the edge in future traversal passes.
    pub async fn get_vid_watch_fof_recommendations(&self, user_address: &str) -> Result<Vec<(String, f64)>> {
        self.fof_traverse_simple(user_address, FofSimpleConfig {
            fn_name:   "get_vid_watch_fof_recommendations",
            edge_type: EDGE_VID_WATCH,
            ts_prop:   PROP_WATCHED_AT,
            ts_alias:  "watched_at",
            half_life: 14.0,
            score:     FofSimpleScore::Weighted(2.0),
            bucket:    FofBucket::VidWatch,
        }).await
    }

    /// Read style_preference edges written by `write_companion_preference_edges`
    /// (AiFriendz chat → music/vid companion signal). Returns tag (with the
    /// `style:` VID prefix stripped) → confidence (0.0–1.0), highest confidence
    /// first, capped at 50.
    ///
    /// Cached in Redis for `STYLE_PREFS_TTL` — unlike FoF (pre-warmed by a
    /// background job), this traversal is only ever invoked from the
    /// synchronous feed request path (`apply_cache_boosts`), so a request-path
    /// cache keeps latency bounded between the infrequent chat-driven writes.
    pub async fn get_style_preferences(&self, user_address: &str) -> Result<HashMap<Box<str>, f32>> {
        let user = checked_address(user_address, "get_style_preferences")?;
        let user_address = user.as_str();
        self.cache_aside(
            async |cache| cache.get_style_preferences(user_address).await,
            |cached| cached,
            async || self.prefixed_preferences(&nql_read::style_preferences(&user), "style:").await,
            async |cache, prefs| cache.set_style_preferences(user_address, prefs).await,
        )
        .await
    }

    /// The rows of a preference read (`vid`, `confidence`), the `prefix` of each VID stripped
    /// (rows without it are dropped), as tag → confidence.
    async fn prefixed_preferences(&self, query: &Stmt, prefix: &str) -> Result<HashMap<Box<str>, f32>> {
        let output = self.execute_query(query).await?;
        Ok(parse_nebula_table(&output, 1, 2)
            .into_iter()
            .filter_map(|(vid, conf)| vid.strip_prefix(prefix).map(|tag| (Box::<str>::from(tag), conf as f32)))
            .collect())
    }

    /// Read `genre_preference` edges — a user's declared favorite genres,
    /// written via `write_genre_preference_edges` (up to 30 slugs; see
    /// `POST /api/v1/genre-preferences/{addr}`) or the companion-signal path
    /// in `write_companion_preference_edges`. Returns genre slug (with the
    /// `genre:` VID prefix stripped) → confidence (0.0–1.0), highest
    /// confidence first, capped at 50.
    ///
    /// GENRE-01: previously unreadable — the old numeric `genre:{id}` VID
    /// format had no id→name mapping reachable from this crate (see the
    /// removed comment on `get_style_preferences`). Now that NFT-side genre
    /// (folded into `tags` at ingestion — `event_processor::elixir_db::
    /// process_enrichment`) and listener-side genre preference both live in
    /// the same kebab-case slug namespace, matching them is a direct
    /// tag-string comparison — exactly how `apply_cache_boosts` already
    /// matches `style_preference` tags against `ScoredNft::tags`.
    ///
    /// Cached in Redis for `GENRE_PREFS_TTL`, same request-path cache-aside
    /// shape as `get_style_preferences` — no background pre-warm job (that is
    /// deliberately a separate, later pass).
    pub async fn get_genre_preferences(&self, user_address: &str) -> Result<HashMap<Box<str>, f32>> {
        let user = checked_address(user_address, "get_genre_preferences")?;
        let user_address = user.as_str();
        self.cache_aside(
            async |cache| cache.get_genre_preferences(user_address).await,
            |cached| cached,
            async || self.prefixed_preferences(&nql_read::genre_preferences(&user), "genre:").await,
            async |cache, prefs| cache.set_genre_preferences(user_address, prefs).await,
        )
        .await
    }

    /// The genre slugs this user DECLARED (edges with `source == "declared"`), strongest first.
    /// Uncached on purpose and separate from `get_genre_preferences` (the recommender's read, which
    /// also sees companion-inferred edges): this one backs the favourites the person sees and restores.
    pub async fn get_declared_genre_slugs(&self, user_address: &str) -> Result<Vec<String>> {
        let user = checked_address(user_address, "get_declared_genre_slugs")?;
        let query = nql_read::declared_genre_slugs(&user);
        let output = self.execute_query(&query).await?;
        Ok(parse_nebula_table(&output, 1, 2)
            .into_iter()
            .filter_map(|(vid, _)| vid.strip_prefix("genre:").map(str::to_string))
            .collect())
    }

    /// Batch-write `recommended_to` edges for a set of served NFTs.
    ///
    /// Called after the engine computes and returns a feed. Each edge records
    /// the score at serve-time and `served = false` (unclicked). When the user
    /// clicks/purchases, `mark_recommendation_served` flips `served = true`.
    ///
    /// Fires in a background task — must not block the API response path.
    /// Best-effort: errors are logged but never propagated.
    ///
    /// For flushing an entire batch of users in one Nebula round-trip, prefer
    /// `write_recommended_to_batch_multi` (called by the buffer flusher).
    pub async fn write_recommended_to_batch(
        &self,
        user_address: &str,
        served: &[(Box<str>, f32)],
    ) -> Result<()> {
        let body = match build_recommended_to_body(user_address, served) {
            Some(b) => b,
            None => return Ok(()),
        };
        let query = body.into_stmt();
        // S30-15: propagate error so caller can log at the call site.
        self.execute_write(&query).await
            .map(|_| ())
            .map_err(|e| {
                error!("Nebula write_recommended_to_batch failed ({} items): {}", served.len(), e);
                e
            })
    }

    /// Write `recommended_to` edges for all users in a flush batch using a single
    /// Nebula round-trip.
    ///
    /// `build_recommended_to_body` is called per user (min-max score normalisation
    /// is per-user), bodies are concatenated after one shared `USE` preamble, and
    /// `execute_write` fires once. At FLUSH_BATCH_SIZE=100 users, this reduces
    /// Nebula connection count from 100 to 1 per 500ms flush interval.
    pub async fn write_recommended_to_batch_multi(
        &self,
        batch: &[(String, Box<[(Box<str>, f32)]>)],
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let total_nfts: usize = batch.iter().map(|(_, p)| p.len()).sum();
        // One USE header (32 bytes) + per-user estimates (130 user vertex + 540/NFT).
        let est_cap = 32 + batch.len() * 130 + total_nfts * 540;
        let mut script = nql_read::Script::with_capacity(est_cap);
        for (addr, pairs) in batch {
            if let Some(body) = build_recommended_to_body(addr, pairs) {
                script.append(body);
            }
        }
        if script.is_empty() {
            return Ok(());
        }
        let query = script.into_stmt();
        self.execute_write(&query).await
            .map(|_| ())
            .map_err(|e| {
                error!(
                    "Nebula write_recommended_to_batch_multi failed ({} users, {} items): {}",
                    batch.len(), total_nfts, e
                );
                e
            })
    }

    /// Mark a `recommended_to` edge as clicked/purchased (served = true).
    ///
    /// Called by the interaction API when the user opens or purchases an NFT
    /// that was served via the recommendation engine. This closes the feedback
    /// loop: the engine now knows its recommendation was acted upon.
    pub async fn mark_recommendation_served(&self, user_address: &str, nft_id: &str) {
        let (Some(user), Some(post)) = (ValidAddr::strict(user_address), PostId::parse(nft_id)) else {
            warn!("mark_recommendation_served: invalid input — addr={user_address} nft={nft_id}");
            return;
        };
        // P3-02: UPDATE EDGE (not UPSERT EDGE) — if the edge doesn't exist (no prior
        // write_recommended_to_batch call for this pair), nothing is written (see
        // `execute_mark_served` for the "not found" answer).
        // UPSERT would create a phantom served=true edge with score=0 and no computed_at,
        // poisoning the feedback-loop query that reads served=true edges.
        let query = nql_read::mark_served(&user, &post);
        if let Err(e) = self.execute_mark_served(&query).await {
            error!("Nebula mark_recommendation_served failed (best-effort): {e}");
        }
    }

    /// Batch-flip `served = true` on multiple `recommended_to` edges in a single nGQL call.
    ///
    /// Replaces the N-subprocess-per-request loop in the API handler (finding 2 from S24
    /// audit). Same UPDATE EDGE ON semantics as the single variant — no-op when edge doesn't
    /// exist, never creates phantom edges.
    pub async fn mark_recommendations_served_batch(&self, user_address: &str, nft_ids: &[String]) {
        if nft_ids.is_empty() {
            return;
        }
        let Some(user) = ValidAddr::strict(user_address) else {
            warn!("mark_recommendations_served_batch: invalid address={user_address}");
            return;
        };
        let mut script = nql_read::Script::with_capacity(nft_ids.len() * 250);
        for nft_id in nft_ids {
            let Some(post) = PostId::parse(nft_id) else {
                warn!("mark_recommendations_served_batch: unsafe nft_id={nft_id} — skipping");
                continue;
            };
            script.push(nql_read::mark_served_line(&user, &post));
        }
        if script.is_empty() {
            return;
        }
        let query = script.into_stmt();
        if let Err(e) = self.execute_mark_served(&query).await {
            error!("Nebula mark_recommendations_served_batch failed ({} items): {e}", nft_ids.len());
        }
    }
}
