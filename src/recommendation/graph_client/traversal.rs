use anyhow::Result;
use std::collections::{HashMap, HashSet};
use tracing::warn;

use super::{nql_read, GraphClient, GraphTransport, Stmt};
use crate::recommendation::cache::RecCache;
use crate::recommendation::follow_suggestions::{self, rank_suggestions, RankedSuggestion, SuggestionSignals};
use crate::recommendation::friends::friend_scores;
use crate::recommendation::graph_transport::parse_nebula_table;
use crate::recommendation::schema_consts::{
    ValidAddr, EDGE_GENRE_PREFERENCE, EDGE_STYLE_PREFERENCE,
};

/// Normalize `raw` to lowercase hex, then validate with `is_safe_address`.
///
/// Every traversal method needs this exact 3-step preamble (S30-09 fix).
/// Returns the validated address on success, bails with a contextual message on failure.
pub(super) fn checked_address(raw: &str, fn_name: &str) -> anyhow::Result<ValidAddr> {
    ValidAddr::normalizing(raw).ok_or_else(|| {
        anyhow::anyhow!("{fn_name}: invalid address: {}", raw)
    })
}

impl<T: GraphTransport> GraphClient<T> {
    // ── What friends did ─────────────────────────────────────────────────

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

    /// Ask the graph what this person's friends did, and store what it adds to each work's score in
    /// the slot the feeds read.
    ///
    /// It never answers from that slot. The hourly update job calls it (through `sync_friends`) and
    /// the slot outlives the hour, so reading it first would hand the job its own previous answer and the
    /// friend signals would then expire without a refresh. A failed read stores nothing: the last
    /// good answer stays until it expires.
    pub async fn refresh_friend_scores(&self, user_address: &str) -> Result<Vec<(String, f32)>> {
        let user = checked_address(user_address, "refresh_friend_scores")?;
        let answer = self.execute_query(&nql_read::friend_actions(&user)).await?;
        let scores = friend_scores(&answer, chrono::Utc::now().timestamp());
        if let Some(ref cache) = self.cache {
            cache.set_friend_scores(user.as_str(), &scores).await;
        }
        Ok(scores)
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
        let following_out = self.execute_query(&nql_read::follows_of(&viewer, 2000)).await?;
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

    /// Read style_preference edges written by `write_companion_preference_edges`
    /// (AiFriendz chat → music/vid companion signal). Returns tag (with the
    /// `style:` VID prefix stripped) → confidence (0.0–1.0), highest confidence
    /// first, capped at 50.
    ///
    /// Cached in Redis for `STYLE_PREFS_TTL` — unlike the friend scores (pre-warmed by a
    /// background job), this traversal is only ever invoked from the
    /// synchronous feed request path (`load_signals`), so a request-path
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
    /// tag-string comparison — exactly how `load_signals` already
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
}
