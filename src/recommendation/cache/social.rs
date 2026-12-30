//! Social graph cache operations on `RecCache`.
//!
//! Covers: what friends did, Nebula vertex-seen bloom filter,
//! and "Who to Follow" user suggestions.

use std::collections::HashMap;

use redis::AsyncCommands;
use tracing::warn;

use super::keys::{CacheKey, FRIEND_SCORES_TTL, NEBULA_QUERY_TTL};
use super::ops::RecCache;

impl RecCache {
    // ── What friends did ──────────────────────────────────────────────────────

    /// What friends add to each work's score (see `friends`), as the last hourly run stored it.
    pub(crate) async fn get_friend_scores(&self, user_address: &str) -> Option<HashMap<Box<str>, f32>> {
        let scores: Vec<(Box<str>, f32)> = self.get_json(&CacheKey::friends(user_address)).await?;
        Some(scores.into_iter().collect())
    }

    pub(crate) async fn set_friend_scores(&self, user_address: &str, scores: &[(String, f32)]) {
        self.set_json(&CacheKey::friends(user_address), scores, FRIEND_SCORES_TTL).await;
    }

    /// Forget them: the person's follows changed, or their account is being erased.
    pub async fn delete_friend_scores(&self, user_address: &str) {
        let mut conn = self.conn_clone();
        if let Err(e) = conn.del::<_, ()>(CacheKey::friends(user_address)).await {
            warn!("RecCache DEL friend scores error for {}: {}", user_address, e);
        }
    }

    // ── Nebula vertex-seen bloom filter ───────────────────────────────────────

    /// Check whether a Nebula graph vertex (user or post) has been upserted before.
    ///
    /// Returns `true` when the vertex-seen bloom filter key exists in Redis.
    /// A `true` result means the caller can skip the `INSERT ... IF NOT EXISTS`
    /// nGQL fragment — the vertex already exists in Nebula with very high probability.
    ///
    /// Returns `false` on any Redis error so the caller falls back to always-upsert.
    pub async fn is_vertex_seen(&self, vid: &str) -> bool {
        let mut conn = self.conn_clone();
        let key = CacheKey::vertex_seen(vid);
        match conn.exists::<_, bool>(&key).await {
            Ok(v) => v,
            Err(_) => false,
        }
    }

    /// Mark a Nebula vertex as confirmed-upserted with a 24-hour TTL.
    ///
    /// Uses SET NX (set-if-not-exists) so concurrent callers are idempotent.
    /// The 24h TTL ensures the bloom filter self-heals if a vertex is removed.
    pub async fn mark_vertex_seen(&self, vid: &str) {
        let mut conn = self.conn_clone();
        let key = CacheKey::vertex_seen(vid);
        let _: Result<(), _> = conn.set_options(
            &key,
            1u8,
            redis::SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(86_400)),
        ).await;
    }

    /// Drop the vertex-seen flag. After a vertex is deleted from the graph (erasure), a surviving flag would
    /// make the next write skip its `INSERT VERTEX IF NOT EXISTS` for up to 24h.
    pub async fn forget_vertex_seen(&self, vid: &str) {
        self.del_key(&CacheKey::vertex_seen(vid)).await;
    }

    // ── "Who to Follow" user suggestions ─────────────────────────────────────

    /// Get cached "Who to Follow" user suggestions for a viewer on a creator's profile.
    pub async fn get_user_suggestions(
        &self,
        viewer: &str,
        creator: &str,
    ) -> Option<Vec<(String, f32)>> {
        self.get_json(&CacheKey::user_suggestions(viewer, creator)).await
    }

    /// Cache "Who to Follow" user suggestions for a viewer on a creator's profile.
    ///
    /// Downcasts f64 → f32 before serialization — resolver only needs ranking precision.
    /// Guards NaN/Inf before the cast — MessagePack round-trips NaN faithfully
    /// (unlike JSON's `null`), so an unguarded value would resurface downstream.
    pub async fn set_user_suggestions(
        &self,
        viewer: &str,
        creator: &str,
        recs: &[(String, f64)],
    ) {
        let recs_f32: Vec<(String, f32)> = recs.iter().map(|(k, v)| {
            let safe = if v.is_finite() {
                *v as f32
            } else {
                warn!(viewer = viewer, creator = creator, score = v, "non-finite user suggestion score from Nebula — storing 0.0");
                0.0f32
            };
            (k.clone(), safe)
        }).collect();
        self.set_json(&CacheKey::user_suggestions(viewer, creator), &recs_f32, NEBULA_QUERY_TTL).await;
    }

    /// Invalidate the "Who to Follow" user-suggestions cache slot for (viewer, creator).
    pub async fn delete_user_suggestions(&self, viewer: &str, creator: &str) {
        self.del_key(&CacheKey::user_suggestions(viewer, creator)).await;
    }
}
