use tracing::warn;

use super::{nql, GraphClient, GraphTransport, normalize_address, map_reaction_weight};
use crate::recommendation::schema_consts::{
    CommentPreview, EventId, GenreSlug, PostId, ReactionType, StyleTag, TimeContext, ValidAddr,
    SPACE_THERAGRAPH, EDGE_GENRE_PREFERENCE, PROP_CONFIDENCE, PROP_SIGNAL_SOURCE,
};

// Every statement below is built by `graph_client::nql` from typed, validated inputs
// (`schema_consts::typed`). This file no longer hand-builds nGQL for the writers.

impl<T: GraphTransport> GraphClient<T> {
    /// Upsert user vertices and insert a `follows` edge.
    ///
    /// Best-effort: logs on failure, never propagates — caller must persist
    /// the canonical follow record in PostgreSQL for durability.
    #[allow(dead_code)] // NEBULA-003: graph_sync bypasses this via execute_write for retry reliability
    pub async fn write_follows_edge(&self, follower: &str, followee: &str, event_id: &str) {
        // VID-CASE-001: normalise before validating so EIP-55 checksummed addresses
        // (mixed-case hex) are accepted instead of silently dropping the edge write.
        let (Some(follower), Some(followee), Some(event)) =
            (ValidAddr::normalizing(follower), ValidAddr::normalizing(followee), EventId::parse(event_id))
        else {
            warn!("write_follows_edge: invalid input");
            return;
        };
        // UPSERT-HOT-001: INSERT VERTEX IF NOT EXISTS (a pure conditional insert, no read
        // when the vertex exists) instead of UPSERT VERTEX; also stops the silent reset of
        // counter properties (followers_count etc.) on every repeat event.
        // SCHEMA-FOLLOWS-TYPE: no follows.type column — the literal "follow" is always
        // deducible from the edge type name and was never read by any query.
        let fwr_vid = follower.vid();
        let fwe_vid = followee.vid();
        // BLOOM-001: skip vertex upsert NQL for vertices already confirmed in Nebula.
        let (fwr_seen, fwe_seen) = self.vertex_bloom_check(&fwr_vid, &fwe_vid).await;
        let query = nql::follows((&follower, fwr_seen), (&followee, fwe_seen), &event);
        self.execute_write_or_dlq("follows_edge", &fwr_vid, &fwe_vid, &query).await;
        // Invalidate all follow-related caches so the next feed open reflects the new
        // edge rather than stale data served for the full TTL (300s for following/prefs,
        // 600s for recs).  Mirrors the five invalidations in the Kafka-path handle_follow
        // (social.rs) so both write paths are complete and permanently in sync.
        if let Some(ref cache) = self.cache {
            cache.delete_following(follower.as_str()).await;
            cache.delete_user_prefs(follower.as_str()).await;
            cache.delete_recommendations(follower.as_str()).await;
            cache.delete_fof_all(follower.as_str()).await;
            cache.delete_user_suggestions(follower.as_str(), followee.as_str()).await;
        }
        self.mark_vertices_seen(fwr_vid, fwe_vid);
    }

    /// Delete the `follows` edge on unfollow.
    #[allow(dead_code)] // NEBULA-003: same bypass as write_follows_edge; available for future HTTP API
    pub async fn delete_follows_edge(&self, follower: &str, followee: &str) {
        // VID-CASE-001: normalise before validating (EIP-55 checksummed → accepted).
        let (Some(follower), Some(followee)) =
            (ValidAddr::normalizing(follower), ValidAddr::normalizing(followee))
        else {
            warn!("delete_follows_edge: invalid input");
            return;
        };
        let query = nql::delete_follows(&follower, &followee);
        self.execute_write_or_dlq("delete_follows_edge", &follower.vid(), &followee.vid(), &query).await;
        // Mirrors the five invalidations in write_follows_edge — unfollow changes
        // the same graph topology, so all five caches must be cleared here too.
        if let Some(ref cache) = self.cache {
            cache.delete_following(follower.as_str()).await;
            cache.delete_user_prefs(follower.as_str()).await;
            cache.delete_recommendations(follower.as_str()).await;
            cache.delete_fof_all(follower.as_str()).await;
            cache.delete_user_suggestions(follower.as_str(), followee.as_str()).await;
        }
    }

    /// Upsert a `view_event` edge — accumulates dwell time across repeated views.
    ///
    /// Uses UPSERT (rank 0) so each (viewer, post) pair has exactly one edge.
    /// `duration_seconds` accumulates: a user who watches 3 times gets the total
    /// dwell recorded, not just the most-recent view. This bounds storage at
    /// O(users × posts_viewed) and makes `sum(duration_seconds)` in FoF queries
    /// return total dwell rather than the last view's duration.
    ///
    /// Only writes when duration_seconds > 0 so zero-dwell noise is filtered.
    /// Best-effort: never propagates errors to caller.
    pub async fn write_view_event(
        &self,
        viewer: &str,
        post_id: &str,
        event_id: &str,
        duration_seconds: u32,
    ) {
        // VID-CASE-001: normalise before validating (EIP-55 checksummed → accepted).
        let (Some(viewer), Some(post), Some(event)) =
            (ValidAddr::normalizing(viewer), PostId::parse(post_id), EventId::parse(event_id))
        else {
            warn!("write_view_event: invalid input — viewer={} post_id={post_id}", normalize_address(viewer));
            return;
        };
        if duration_seconds == 0 {
            return;
        }
        let vwr_vid = viewer.vid();
        let pid_vid = post.vid();
        // BLOOM-001: skip vertex upsert NQL for vertices already confirmed in Nebula.
        let (vwr_seen, pid_seen) = self.vertex_bloom_check(&vwr_vid, &pid_vid).await;
        let query = nql::view_event((&viewer, vwr_seen), (&post, pid_seen), &event, duration_seconds);
        self.execute_write_or_dlq("view_event_edge", viewer.as_str(), post.as_str(), &query).await;
        self.mark_vertices_seen(vwr_vid, pid_vid);
    }

    /// UPSERT the `creator_affinity` edge, accumulating view count and dwell time.
    ///
    /// Uses NebulaGraph UPSERT semantics: on first insert defaults are applied,
    /// then SET expressions reference the current (now-defaulted) values so the
    /// counters accumulate correctly across repeated calls.
    ///
    /// affinity_score uses exponential decay toward a 0-10 ceiling:
    /// score = 10 * (1 - e^(-total/1800)) saturates at 10.0 after ~30 min of total
    /// watch time and is monotonically increasing. The SET clause evaluates after
    /// the accumulation, so total_duration_secs already includes the new duration.
    pub async fn write_creator_affinity(
        &self,
        viewer: &str,
        creator: &str,
        view_duration_secs: u32,
    ) {
        // VID-CASE-001: normalise before validating (EIP-55 checksummed → accepted).
        let (Some(viewer), Some(creator)) =
            (ValidAddr::normalizing(viewer), ValidAddr::normalizing(creator))
        else {
            warn!(
                "write_creator_affinity: invalid input — viewer={} creator={}",
                normalize_address(viewer),
                normalize_address(creator)
            );
            return;
        };
        if viewer == creator {
            return;
        }
        let vwr_vid = viewer.vid();
        let ctr_vid = creator.vid();
        // BLOOM-001: skip vertex upsert NQL for vertices already confirmed in Nebula.
        let (vwr_seen, ctr_seen) = self.vertex_bloom_check(&vwr_vid, &ctr_vid).await;
        let query = nql::creator_affinity((&viewer, vwr_seen), (&creator, ctr_seen), view_duration_secs);
        self.execute_write_or_dlq("creator_affinity_edge", viewer.as_str(), creator.as_str(), &query).await;
        self.mark_vertices_seen(vwr_vid, ctr_vid);
    }

    /// UPSERT a `music_listen` edge — accumulates duration and pct_played.
    ///
    /// UPSERT semantics: one edge per (listener, post). duration_seconds sums
    /// across repeated listens. pct_played uses a running weighted geometric mean
    /// so full plays dominate over skips (Raph Levien). 10-day half-life in FoF.
    ///
    /// Rate limiting: caller (dispatch_graph_interaction) checks Redis key
    /// `listen:{user}:{nft_id}` with 1h TTL — skips Nebula write on cache hit
    /// to prevent loop listeners from inflating graph edges (Spotify engineers).
    pub async fn write_music_listen_edge(
        &self,
        listener: &str,
        post_id: &str,
        event_id: &str,
        duration_seconds: u32,
        pct_played: f32,
    ) {
        let (Some(listener), Some(post), Some(event)) =
            (ValidAddr::normalizing(listener), PostId::parse(post_id), EventId::parse(event_id))
        else {
            warn!("write_music_listen_edge: invalid input — listener={} post_id={post_id}", normalize_address(listener));
            return;
        };
        if duration_seconds == 0 {
            return;
        }
        let pct = pct_played.clamp(0.0, 1.0);
        let lsn_vid = listener.vid();
        let pid_vid = post.vid();
        let (lsn_seen, pid_seen) = self.vertex_bloom_check(&lsn_vid, &pid_vid).await;
        // Geometric mean update for pct_played: new = sqrt(old * pct) — dampens
        // the influence of any single play, prevents full-plays from saturating to 1.0
        // after 2 loops, and keeps skips from dragging quality to 0.0 permanently.
        let query = nql::music_listen((&listener, lsn_seen), (&post, pid_seen), &event, duration_seconds, pct);
        self.execute_write_or_dlq("music_listen_edge", listener.as_str(), post.as_str(), &query).await;
        self.mark_vertices_seen(lsn_vid, pid_vid);
    }

    pub async fn write_vid_watch_edge(
        &self,
        viewer: &str,
        post_id: &str,
        event_id: &str,
        duration_seconds: u32,
        pct_played: f32,
    ) {
        let post_id = post_id.trim();
        // The post id keeps the looser `is_safe_id` rule this writer has always used
        // (`PostId::parse_lenient`). The event id used to be interpolated here without
        // any validation; the typed builder cannot take a raw string, so it is now
        // checked with `is_safe_id` like every other writer's event id (its only caller
        // builds it as `fw:{user}:{nft_id}`, which passes).
        let (Some(viewer), Some(post), Some(event)) =
            (ValidAddr::normalizing(viewer), PostId::parse_lenient(post_id), EventId::parse(event_id))
        else {
            warn!("write_vid_watch_edge: invalid input — viewer={} post={post_id}", normalize_address(viewer));
            return;
        };
        let dur = duration_seconds.min(7200);
        let pct = pct_played.clamp(0.0, 1.0);
        let v_vid = viewer.vid();
        let p_vid = post.vid();
        let (v_seen, p_seen) = self.vertex_bloom_check(&v_vid, &p_vid).await;
        let query = nql::vid_watch((&viewer, v_seen), (&post, p_seen), &event, dur, pct);
        self.execute_write_or_dlq("vid_watch_edge", viewer.as_str(), post.as_str(), &query).await;
        self.mark_vertices_seen(v_vid, p_vid);
    }

    /// Accumulate `creator_affinity` from a music listen.
    ///
    /// Uses geometric mean for affinity_score accumulation so loop listeners
    /// (same creator 50× in a day) don't saturate the score to 10.0 after 2 plays
    /// (Raph Levien). pct_played quality multiplier: full listen = 1.0×, skip = 0.12×.
    pub async fn write_music_creator_affinity(
        &self,
        listener: &str,
        creator: &str,
        duration_seconds: u32,
        pct_played: f32,
    ) {
        let (Some(listener), Some(creator)) =
            (ValidAddr::normalizing(listener), ValidAddr::normalizing(creator))
        else {
            warn!(
                "write_music_creator_affinity: invalid input — listener={} creator={}",
                normalize_address(listener),
                normalize_address(creator)
            );
            return;
        };
        if listener == creator {
            return;
        }
        let pct = pct_played.clamp(0.0, 1.0);
        // Quality-weighted duration: a full listen contributes 100% of duration_seconds;
        // a 12% skip contributes only 12%. Matches Spotify's approach of weighting
        // listen quality into creator affinity rather than raw play counts.
        let quality_secs = ((duration_seconds as f32) * pct) as u32;
        let lsn_vid = listener.vid();
        let ctr_vid = creator.vid();
        let (lsn_seen, ctr_seen) = self.vertex_bloom_check(&lsn_vid, &ctr_vid).await;
        let query = nql::creator_affinity((&listener, lsn_seen), (&creator, ctr_seen), quality_secs);
        self.execute_write_or_dlq("music_creator_affinity_edge", listener.as_str(), creator.as_str(), &query).await;
        self.mark_vertices_seen(lsn_vid, ctr_vid);
    }

    /// Write style_preference + genre_preference edges from a companion signal.
    ///
    /// UPSERT semantics: confidence = old * 0.7 + extracted * 0.3 (EMA).
    /// Companion source decays at 3-day half-life (vs listen's 10-day).
    pub async fn write_companion_preference_edges(
        &self,
        user: &str,
        style_tags: &[String],
        genre_ids: &[i32],
        confidence: f32,
        time_context: &str,
    ) {
        let Some(user) = ValidAddr::normalizing(user) else {
            warn!("write_companion_preference_edges: invalid user={}", normalize_address(user));
            return;
        };
        // Omitted time_context (serde default "") means "anytime". Anything
        // else must pass the strict validator: the value is interpolated into
        // a string literal, so an unsafe one skips the whole write.
        let Some(time_ctx) = TimeContext::resolve(time_context) else {
            warn!("write_companion_preference_edges: unsafe time_context skipped");
            return;
        };
        let conf = confidence.clamp(0.0, 1.0);
        let usr_vid = user.vid();
        let (usr_seen, _) = self.vertex_bloom_check(&usr_vid, &usr_vid).await;

        for tag in style_tags {
            let Some(tag) = StyleTag::sanitize(tag) else { continue };
            let query = nql::companion_style_preference((&user, usr_seen), &tag, conf, &time_ctx);
            self.execute_write_or_dlq("companion_style_edge", user.as_str(), &tag.vid(), &query).await;
        }

        for genre_id in genre_ids {
            let genre_vid = format!("genre:{genre_id}");
            let query = nql::companion_genre_preference((&user, usr_seen), *genre_id, conf);
            self.execute_write_or_dlq("companion_genre_edge", user.as_str(), &genre_vid, &query).await;
        }

        self.mark_vertices_seen(usr_vid, String::new());
    }

    /// Write `genre_preference` edges for a user's explicitly declared
    /// favorite genres (up to 30 kebab-case slugs).
    ///
    /// GENRE-01: distinct from `write_companion_preference_edges`'s
    /// `genre_ids` handling, which is a narrow (max 3), AI-chat-derived signal
    /// using the old opaque numeric `genre:{id}` VID format. This is the wide
    /// (≤30), user-declared preference path using the canonical kebab-case
    /// slug VID format `genre:{slug}` — the same slug namespace NFT content
    /// tags use (see `event_processor::elixir_db::process_enrichment`).
    ///
    /// Same UPSERT + EMA-confidence semantics as `write_companion_preference_edges`
    /// (`new = old * 0.7 + 1.0 * 0.3`, source = "declared") so re-submitting an
    /// unchanged preference list reinforces rather than flickers. Callers must
    /// cap `genre_slugs` at 30 before calling — this method does not
    /// re-truncate, matching `write_companion_preference_edges`'s contract
    /// (validation lives at the API boundary). Each slug is re-sanitized via
    /// `GenreSlug::sanitize` before being embedded in a VID; slugs that
    /// sanitize to empty are skipped. Best-effort; never propagates errors.
    pub async fn write_genre_preference_edges(&self, user: &str, genre_slugs: &[String]) {
        let Some(user) = ValidAddr::normalizing(user) else {
            warn!("write_genre_preference_edges: invalid user={}", normalize_address(user));
            return;
        };
        let usr_vid = user.vid();
        let (usr_seen, _) = self.vertex_bloom_check(&usr_vid, &usr_vid).await;

        for slug in genre_slugs {
            let Some(slug) = GenreSlug::sanitize(slug) else { continue };
            let query = nql::declared_genre_preference((&user, usr_seen), &slug);
            self.execute_write_or_dlq("genre_preference_edge", user.as_str(), &slug.vid(), &query).await;
        }

        self.mark_vertices_seen(usr_vid, String::new());
    }

    /// REPLACE a user's DECLARED favourite genres with `genre_slugs`: upsert the submitted
    /// slugs (as `write_genre_preference_edges`), then delete the user's `declared`
    /// `genre_preference` edges whose slug is no longer submitted. Edges with any other
    /// `source` (companion-inferred) are never read for deletion, so never touched. If the
    /// declared set cannot be read, nothing is deleted. Best-effort; never propagates errors.
    pub async fn replace_declared_genre_edges(&self, user: &str, genre_slugs: &[String]) {
        self.write_genre_preference_edges(user, genre_slugs).await;
        let user_norm = normalize_address(user);
        if let Some(user) = ValidAddr::normalizing(&user_norm) {
            let kept: std::collections::HashSet<String> =
                genre_slugs.iter().filter_map(|s| GenreSlug::sanitize(s)).map(|g| g.as_str().to_string()).collect();
            match self.get_declared_genre_slugs(user.as_str()).await {
                Ok(declared) => {
                    let removed: Vec<GenreSlug> = declared
                        .into_iter()
                        .filter(|s| !kept.contains(s))
                        .filter_map(|s| GenreSlug::sanitize(&s))
                        .collect();
                    if let Some(query) = nql::delete_declared_genres(&user, &removed) {
                        self.execute_write_or_dlq("genre_preference_edge_delete", user.as_str(), "declared_genres", &query).await;
                    }
                }
                Err(e) => warn!("replace_declared_genre_edges: could not read declared genres, nothing deleted: {e}"),
            }
        }
        // The recommender's cached read of this user's genre preferences is now stale.
        if let Some(ref cache) = self.cache {
            cache.delete_genre_preferences(&user_norm).await;
        }
    }

    /// Insert a `comments_on` edge.
    pub async fn write_comments_on(
        &self,
        commenter: &str,
        post_id: &str,
        event_id: &str,
        comment_preview: &str,
    ) {
        // VID-CASE-001: normalise before validating (EIP-55 checksummed → accepted).
        let (Some(commenter), Some(post), Some(event)) =
            (ValidAddr::normalizing(commenter), PostId::parse(post_id), EventId::parse(event_id))
        else {
            warn!("write_comments_on: invalid input — commenter={} post_id={post_id}", normalize_address(commenter));
            return;
        };
        // Truncated to 120 chars with every character that could break an nGQL string stripped.
        let preview = CommentPreview::sanitize(comment_preview);
        // NEBULA-002: the edge rank derives from event_id via schema_consts::comment_rank
        // (inside `nql::comments_on`), shared with graph_sync's inner_sync_comment.
        let cmtr_vid = commenter.vid();
        let pid_vid = post.vid();
        // BLOOM-001: skip vertex upsert NQL for vertices already confirmed in Nebula.
        let (cmtr_seen, pid_seen) = self.vertex_bloom_check(&cmtr_vid, &pid_vid).await;
        let query = nql::comments_on((&commenter, cmtr_seen), (&post, pid_seen), &event, &preview, false);
        self.execute_write_or_dlq("comments_on_edge", &cmtr_vid, &pid_vid, &query).await;
        self.mark_vertices_seen(cmtr_vid, pid_vid);
    }

    /// Upsert user + post vertices and insert a `likes` edge.
    pub async fn write_likes_edge(
        &self,
        liker: &str,
        post_id: &str,
        event_id: &str,
        reaction_type: &str,
    ) {
        // VID-CASE-001: normalise before validating (EIP-55 checksummed → accepted).
        let (Some(liker), Some(post), Some(event), Some(reaction)) = (
            ValidAddr::normalizing(liker),
            PostId::parse(post_id),
            EventId::parse(event_id),
            ReactionType::parse(reaction_type),
        ) else {
            warn!(
                "write_likes_edge: invalid input — liker={} post_id={post_id} reaction_type={reaction_type}",
                normalize_address(liker)
            );
            return;
        };
        // Map reaction_type to edge weight via shared function so the Kafka event
        // processor and API interaction handler both produce consistent weights.
        let weight = map_reaction_weight(reaction.as_str());
        let lkr_vid = liker.vid();
        let pid_vid = post.vid();
        // BLOOM-001: skip vertex upsert NQL for vertices already confirmed in Nebula.
        let (lkr_seen, pid_seen) = self.vertex_bloom_check(&lkr_vid, &pid_vid).await;
        let query = nql::likes((&liker, lkr_seen), (&post, pid_seen), &event, &reaction, weight);
        self.execute_write_or_dlq("likes_edge", &lkr_vid, &pid_vid, &query).await;
        self.mark_vertices_seen(lkr_vid, pid_vid);
    }

    /// Write a dedicated `purchases` edge (migration 15).
    ///
    /// Separate from `write_likes_edge` so the purchases edge type carries only
    /// purchase events and `get_purchase_fof_recommendations` can traverse it at
    /// storaged level without a graphd-side WHERE filter on reaction_type.
    ///
    /// Best-effort: never propagates errors to the caller.
    pub async fn write_purchases_edge(
        &self,
        buyer: &str,
        post_id: &str,
        event_id: &str,
    ) {
        // VID-CASE-001: normalise before validating (EIP-55 checksummed → accepted).
        let (Some(buyer), Some(post), Some(event)) =
            (ValidAddr::normalizing(buyer), PostId::parse(post_id), EventId::parse(event_id))
        else {
            warn!("write_purchases_edge: invalid input — buyer={} post_id={post_id}", normalize_address(buyer));
            return;
        };
        let buyer_vid = buyer.vid();
        let pid_vid = post.vid();
        // BLOOM-001: skip vertex upsert NQL for vertices already confirmed in Nebula.
        let (buyer_seen, pid_seen) = self.vertex_bloom_check(&buyer_vid, &pid_vid).await;
        let query = nql::purchases((&buyer, buyer_seen), (&post, pid_seen), &event);
        self.execute_write_or_dlq("purchases_edge", &buyer_vid, &pid_vid, &query).await;
        // Invalidate the buyer's FoF and recommendation caches so their followers
        // see the purchase signal on the next feed open rather than after the full TTL.
        if let Some(ref cache) = self.cache {
            cache.delete_fof_all(buyer.as_str()).await;
            cache.delete_recommendations(buyer.as_str()).await;
        }
        self.mark_vertices_seen(buyer_vid, pid_vid);
    }

    /// Write a `bookmarked` edge when a user saves content via the REST API.
    ///
    /// S30-05: InteractionType::Save fell to the `_ => {}` arm — no Nebula write
    /// happened for bookmark events submitted through the API interaction endpoint.
    /// This mirrors graph_sync::sync_bookmark: IF NOT EXISTS preserves the original
    /// bookmarked_at timestamp on duplicate save events (idempotent).
    pub async fn write_bookmark_edge(&self, user: &str, post_id: &str, event_id: &str) {
        let (Some(user), Some(post), Some(event)) =
            (ValidAddr::normalizing(user), PostId::parse(post_id), EventId::parse(event_id))
        else {
            warn!("write_bookmark_edge: invalid input — user={} post_id={post_id}", normalize_address(user));
            return;
        };
        let usr_vid = user.vid();
        let pid_vid = post.vid();
        // BLOOM-001: skip vertex upsert NQL for vertices already confirmed in Nebula.
        let (usr_seen, pid_seen) = self.vertex_bloom_check(&usr_vid, &pid_vid).await;
        let query = nql::bookmarked((&user, usr_seen), (&post, pid_seen), &event);
        self.execute_write_or_dlq("bookmarked_edge", &usr_vid, &pid_vid, &query).await;
        self.mark_vertices_seen(usr_vid, pid_vid);
    }

    /// Delete the `bookmarked` edge when a user removes a save via the REST API.
    pub async fn delete_bookmark_edge(&self, user: &str, post_id: &str) {
        let (Some(user), Some(post)) = (ValidAddr::normalizing(user), PostId::parse(post_id)) else {
            warn!("delete_bookmark_edge: invalid input — user={} post_id={post_id}", normalize_address(user));
            return;
        };
        let query = nql::delete_bookmarked(&user, &post);
        self.execute_write_or_dlq("delete_bookmark_edge", &user.vid(), &post.vid(), &query).await;
    }
}

/// nGQL that reads the slugs a user DECLARED (`source == "declared"`), strongest first. Companion-inferred edges are excluded.
pub(crate) fn declared_genre_slugs_query(usr_vid: &str) -> String {
    format!(
        "USE {space};\nGO FROM \"{usr_vid}\" OVER {e} WHERE {e}.{src} == \"declared\" \
         YIELD dst(edge) AS genre_vid, {e}.{conf} AS conf\n| ORDER BY conf DESC\n  LIMIT 50;",
        space = SPACE_THERAGRAPH,
        e = EDGE_GENRE_PREFERENCE,
        src = PROP_SIGNAL_SOURCE,
        conf = PROP_CONFIDENCE,
    )
}
