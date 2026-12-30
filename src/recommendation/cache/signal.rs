//! Session signal, topic affinity, and board cache operations on `RecCache`.

use std::collections::HashMap;

use redis::AsyncCommands;
use tracing::warn;

use super::keys::{CacheKey, GENRE_PREFS_TTL, SESSION_TTL, STYLE_PREFS_TTL, SessionSignal};
use super::ops::RecCache;

/// A stored topic affinity: the score as plain decimal text, written by the indexer (`TopicAffinity`). Anything else is
/// no score.
fn parse_affinity(raw: &[u8]) -> Option<f32> {
    std::str::from_utf8(raw).ok()?.parse::<f32>().ok().filter(|score| score.is_finite())
}

impl RecCache {
    // ── Session recency signals ───────────────────────────────────────────────

    /// Prepend several session signals (oldest first) in ONE round trip: LPUSH of all values + LTRIM + EXPIRE as a
    /// single pipeline, the batched view path's counterpart of [`append_session_signal`](Self::append_session_signal).
    /// The list still holds only the 20 newest. Best-effort, like the single append.
    pub async fn append_session_signals(&self, user_address: &str, signals: Vec<SessionSignal>) {
        if signals.is_empty() {
            return;
        }
        let key = CacheKey::session(user_address);
        let mut raws: Vec<Vec<u8>> = Vec::with_capacity(signals.len());
        for signal in &signals {
            match Self::encode(signal) {
                Ok(raw) => raws.push(raw),
                Err(e) => warn!("SessionSignal serialize error for {}: {}", user_address, e),
            }
        }
        if raws.is_empty() {
            return;
        }
        let mut conn = self.conn_clone();
        if let Err(e) = redis::pipe()
            .lpush(&key, raws)
            .ignore()
            .ltrim(&key, 0, 19)
            .ignore()
            .expire(&key, SESSION_TTL as i64)
            .ignore()
            .query_async::<()>(&mut conn)
            .await
        {
            warn!("RecCache session signals pipeline failed for {}: {}", user_address, e);
        }
    }

    /// Prepend a session signal to the user's session list and trim to 20 entries.
    ///
    /// LPUSH + LTRIM + EXPIRE are issued as a single pipeline (one round-trip).
    /// Silently ignores errors — session signals are best-effort.
    pub async fn append_session_signal(&self, user_address: &str, signal: SessionSignal) {
        let key = CacheKey::session(user_address);
        let raw = match Self::encode(&signal) {
            Ok(s) => s,
            Err(e) => {
                warn!("SessionSignal serialize error for {}: {}", user_address, e);
                return;
            }
        };
        let mut conn = self.conn_clone();
        if let Err(e) = redis::pipe()
            .lpush(&key, &raw)
            .ignore()
            .ltrim(&key, 0, 19)
            .ignore()
            .expire(&key, SESSION_TTL as i64)
            .ignore()
            .query_async::<()>(&mut conn)
            .await
        {
            warn!("RecCache session signal pipeline failed for {}: {}", user_address, e);
        }
    }

    /// Return the most-recent session signals for a user (up to 20).
    ///
    /// Malformed entries are silently skipped.
    pub async fn get_session_signals(&self, user_address: &str) -> Vec<SessionSignal> {
        let key = CacheKey::session(user_address);
        let mut conn = self.conn_clone();
        let raws: Vec<Vec<u8>> = match conn.lrange::<_, Vec<Vec<u8>>>(&key, 0, 19).await {
            Ok(v) => v,
            Err(e) => {
                warn!("RecCache LRANGE session error for {}: {}", key, e);
                return vec![];
            }
        };
        raws.iter()
            .filter_map(|s| Self::decode::<SessionSignal>(s).ok())
            .collect()
    }

    // ── Topic affinity ────────────────────────────────────────────────────────

    /// Fetch topic affinity scores for a set of tags for a given user.
    ///
    /// Uses Redis MGET so all lookups are one round-trip.
    /// Keys are `topic_affinity:{addr}:{tag}` written by Elixir RecommendationSurfaceController.
    /// Returns a map of tag → affinity score (0.0–10.0). Missing keys are absent from the map.
    /// EFF-007: accepts &[&str] so callers can pass a Vec<&str> directly, avoiding
    /// O(unique_tags) String heap allocations on every feed request.
    pub async fn mget_topic_affinities(
        &self,
        user_address: &str,
        tags: &[&str],
    ) -> HashMap<Box<str>, f32> {
        if tags.is_empty() {
            return HashMap::new();
        }
        let addr_lower = user_address.to_lowercase();
        let keys: Vec<String> = tags
            .iter()
            .map(|t| CacheKey::topic_affinity(&addr_lower, t))
            .collect();

        let mut conn = self.conn_clone();
        // Bytes, not strings: one value in another format must not fail the read of all the others.
        let raw_vals: Vec<Option<Vec<u8>>> = match redis::cmd("MGET")
            .arg(&keys)
            .query_async(&mut conn)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                warn!("RecCache MGET topic_affinity error: {}", e);
                return HashMap::new();
            }
        };

        tags.iter()
            .zip(raw_vals.iter())
            .filter_map(|(tag, raw)| {
                raw.as_deref()
                    .and_then(parse_affinity)
                    .map(|score| ((*tag).into(), score))
            })
            .collect()
    }

    // ── Companion style preferences ───────────────────────────────────────────
    //
    // Cached read of style_preference Nebula edges written by
    // write_companion_preference_edges (AiFriendz chat → music/vid companion
    // signal). See graph_client::get_style_preferences for the traversal.

    pub async fn get_style_preferences(&self, user_address: &str) -> Option<HashMap<Box<str>, f32>> {
        self.get_json(&CacheKey::style_prefs(user_address)).await
    }

    pub async fn set_style_preferences(&self, user_address: &str, prefs: &HashMap<Box<str>, f32>) {
        self.set_json(&CacheKey::style_prefs(user_address), prefs, STYLE_PREFS_TTL).await;
    }

    // ── Declared genre preferences ────────────────────────────────────────────
    //
    // Cached read of genre_preference Nebula edges written by
    // write_genre_preference_edges (explicit listener-declared taste, up to 30
    // slugs) and any future companion-signal genre writes. See
    // graph_client::get_genre_preferences for the traversal.

    pub async fn get_genre_preferences(&self, user_address: &str) -> Option<HashMap<Box<str>, f32>> {
        self.get_json(&CacheKey::genre_prefs(user_address)).await
    }

    pub async fn set_genre_preferences(&self, user_address: &str, prefs: &HashMap<Box<str>, f32>) {
        self.set_json(&CacheKey::genre_prefs(user_address), prefs, GENRE_PREFS_TTL).await;
    }

    /// Invalidate the cached genre-preference read — call after
    /// `write_genre_preference_edges` so the next feed request within
    /// `GENRE_PREFS_TTL` sees the new declaration immediately instead of a
    /// stale (possibly empty) cached read.
    pub async fn delete_genre_preferences(&self, user_address: &str) {
        self.del_key(&CacheKey::genre_prefs(user_address)).await;
    }

    // ── Board cache ───────────────────────────────────────────────────────────

    pub async fn get_board<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.get_json(&CacheKey::board(key)).await
    }

    pub async fn set_board<T: serde::Serialize>(&self, key: &str, value: &T, ttl_secs: u64) {
        self.set_json(&CacheKey::board(key), value, ttl_secs).await;
    }
}

#[cfg(test)]
mod topic_affinity_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    // The same file, byte for byte, as theragraph-indexer/test/support/fixtures: the indexer writes these, this reads them.
    const FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/topic-affinity-v1.json");
    const SHA256: &str = "02fe0a37ae74f37de868fbd32323342a8df6c1e8bed3f9c71659ce7aa0700b5e";

    fn fixture() -> serde_json::Value {
        serde_json::from_slice(FIXTURE).expect("the fixture is JSON")
    }

    fn cases() -> Vec<(f32, String)> {
        fixture()["cases"]
            .as_array()
            .expect("cases")
            .iter()
            .map(|c| (c["score"].as_f64().expect("score") as f32, c["wire"].as_str().expect("wire").to_string()))
            .collect()
    }

    #[test]
    fn what_the_indexer_writes_is_read() {
        assert_eq!(hex::encode(Sha256::digest(FIXTURE)), SHA256);
        let f = fixture();
        assert_eq!(
            CacheKey::topic_affinity(f["address"].as_str().expect("address"), f["topic"].as_str().expect("topic")),
            f["key"].as_str().expect("key"),
        );
        for (score, wire) in cases() {
            assert_eq!(parse_affinity(wire.as_bytes()), Some(score), "{wire}");
        }
    }

    // Live (runs only with REDIS_URL).
    #[tokio::test]
    async fn one_value_in_another_format_does_not_cost_the_others() {
        let Ok(url) = std::env::var("REDIS_URL") else { return };
        let Some(cache) = RecCache::connect(&url).await else { return };
        let user = format!("0x{:0>40}", uuid::Uuid::new_v4().simple());
        let (score, wire) = cases().remove(1);
        let mut conn = cache.conn_clone();
        // An Erlang term (`term_to_binary(1.5)`): what was stored before, and not UTF-8.
        let term: &[u8] = &[131, 70, 63, 248, 0, 0, 0, 0, 0, 0];
        for (topic, value) in [("music", wire.as_bytes()), ("old", term)] {
            let _: () = conn
                .set_ex(CacheKey::topic_affinity(&user, topic), value, 60)
                .await
                .expect("seed");
        }

        let read = cache.mget_topic_affinities(&user, &["music", "old", "absent"]).await;

        assert_eq!(read.len(), 1);
        assert_eq!(read.get("music"), Some(&score));
    }
}
