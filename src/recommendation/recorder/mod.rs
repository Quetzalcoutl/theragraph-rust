//! Async database and cache I/O for user preferences.
//!
//! This module wraps the pure domain logic in [`super::model`] with async
//! database access via sqlx and Redis cache operations via [`super::cache`].
//!
//! Pure types and functions with no I/O live in [`super::model`].
//!
//! ## Module layout
//!
//! | sub-module | contents |
//! |-----------|----------|
//! | `seeding` | Onboarding + cold-start seeding (seed_from_presets, seed_from_genesis_eureka, write_tag_preferences_delta, sync_creator_affinity_to_prefs) |
//! | `decay`   | apply_preference_decay — daily maintenance pass |
//! | `rebuild` | rebuild_user_preferences / rebuild_all_user_preferences — on-demand recovery by replaying user_interactions |

mod decay;
mod rebuild;
mod seeding;

pub use decay::*;
pub use rebuild::*;
pub use seeding::*;

use anyhow::Result;
use crate::database::IndexerDb;
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use super::cache::{rec_dirty_debounce_secs, RecCache};
use super::model::{
    apply_interaction_to_prefs, interaction_weight, EvictionPolicy, InteractionEvent,
    InteractionType, UserPreferences,
};

// ── Database row mapping ──────────────────────────────────────────────────────

/// Database row for preferences
#[derive(Debug, sqlx::FromRow)]
struct PreferencesRow {
    user_address: String,
    snap_affinity: f32,
    art_affinity: f32,
    music_affinity: f32,
    vid_affinity: f32,
    tag_preferences: serde_json::Value,
    creator_preferences: serde_json::Value,
    total_likes: i32,
    total_purchases: i32,
    total_views: i32,
}

/// Convert a database row into `UserPreferences`, returning an error on corrupt JSON.
///
/// Centralises the row→struct mapping so both `get_or_create_preferences` and
/// `load_or_insert_prefs_for_update` use identical deserialisation logic.
fn row_to_prefs(row: PreferencesRow) -> Result<UserPreferences> {
    let tag_preferences = serde_json::from_value(row.tag_preferences)
        .map_err(|e| anyhow::anyhow!("Corrupt tag_preferences for {}: {}", row.user_address, e))?;
    let creator_preferences = serde_json::from_value(row.creator_preferences)
        .map_err(|e| anyhow::anyhow!("Corrupt creator_preferences for {}: {}", row.user_address, e))?;
    Ok(UserPreferences {
        user_address: row.user_address,
        snap_affinity: row.snap_affinity,
        art_affinity: row.art_affinity,
        music_affinity: row.music_affinity,
        vid_affinity: row.vid_affinity,
        tag_preferences,
        creator_preferences,
        total_likes: row.total_likes,
        total_purchases: row.total_purchases,
        total_views: row.total_views,
    })
}

// ── Transaction-level helpers ─────────────────────────────────────────────────

/// Load the preferences row for `addr` within `tx`, inserting defaults if no row exists yet.
///
/// FIX new-user-prefs-update-race: The original code called `INSERT … ON CONFLICT DO NOTHING`
/// and then immediately used in-memory defaults — meaning two concurrent first-time requests
/// would each apply their event to an independent default struct and the second `UPDATE` would
/// overwrite the first interaction permanently.
///
/// This helper always re-issues `SELECT … FOR UPDATE` after the INSERT so that:
/// - If this transaction won the insert race, the lock is acquired on the freshly inserted row.
/// - If a concurrent transaction won, the re-SELECT blocks until that transaction commits, then
///   reads the committed row and acquires the FOR UPDATE lock on it.
///
/// Either way the caller receives the actual committed row — never a stale in-memory default —
/// and the lock prevents any further concurrent writes until this transaction commits.
async fn load_or_insert_prefs_for_update<'t>(
    tx: &mut sqlx::Transaction<'t, sqlx::Postgres>,
    addr: &str,
) -> Result<UserPreferences> {
    // First attempt: lock an existing row.
    let result = sqlx::query_as::<_, PreferencesRow>(
        r#"
        SELECT
            user_address,
            snap_affinity::real, art_affinity::real, music_affinity::real, vid_affinity::real,
            tag_preferences, creator_preferences, total_likes, total_purchases, total_views
        FROM user_preferences
        WHERE user_address = $1
        FOR UPDATE
        "#,
    )
    .bind(addr)
    .fetch_optional(&mut **tx)
    .await?;

    if let Some(row) = result {
        return row_to_prefs(row);
    }

    // Row does not exist yet — insert default values, tolerating a concurrent winner.
    let new_prefs = UserPreferences {
        user_address: addr.to_string(),
        ..Default::default()
    };
    let tag_json = serde_json::to_value(&new_prefs.tag_preferences)?;
    let creator_json = serde_json::to_value(&new_prefs.creator_preferences)?;
    sqlx::query(
        r#"
        INSERT INTO user_preferences
            (id, user_address, snap_affinity, art_affinity, music_affinity, vid_affinity,
             tag_preferences, creator_preferences, total_likes, total_purchases, total_views,
             last_activity_at, inserted_at, updated_at)
        VALUES
            (gen_random_uuid(), $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW(), NOW(), NOW())
        ON CONFLICT (user_address) DO NOTHING
        "#,
    )
    .bind(addr)
    .bind(new_prefs.snap_affinity)
    .bind(new_prefs.art_affinity)
    .bind(new_prefs.music_affinity)
    .bind(new_prefs.vid_affinity)
    .bind(&tag_json)
    .bind(&creator_json)
    .bind(new_prefs.total_likes)
    .bind(new_prefs.total_purchases)
    .bind(new_prefs.total_views)
    .execute(&mut **tx)
    .await?;

    // Re-SELECT after INSERT: reads the committed row regardless of which concurrent
    // transaction won the insert race. The FOR UPDATE lock serialises further writes.
    let row = sqlx::query_as::<_, PreferencesRow>(
        r#"
        SELECT
            user_address,
            snap_affinity::real, art_affinity::real, music_affinity::real, vid_affinity::real,
            tag_preferences, creator_preferences, total_likes, total_purchases, total_views
        FROM user_preferences
        WHERE user_address = $1
        FOR UPDATE
        "#,
    )
    .bind(addr)
    .fetch_one(&mut **tx)
    .await?;

    row_to_prefs(row)
}

/// Persist `prefs` to `user_preferences` via the provided executor.
///
/// FIX update-prefs-sql-duplication: accepts any `sqlx::Executor` so the caller
/// can pass either a `&PgPool` (used by `seed_from_presets`) or a `&mut *tx`
/// inside an open transaction (used by `update_preferences_from_interaction`).
/// The UPDATE query text now lives in exactly one place.
async fn save_preferences<'e, E>(executor: E, prefs: &UserPreferences) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let tag_prefs_json = serde_json::to_value(&prefs.tag_preferences)?;
    let creator_prefs_json = serde_json::to_value(&prefs.creator_preferences)?;

    sqlx::query(
        r#"
        UPDATE user_preferences SET
            snap_affinity = $2,
            art_affinity = $3,
            music_affinity = $4,
            vid_affinity = $5,
            tag_preferences = $6,
            creator_preferences = $7,
            total_likes = $8,
            total_purchases = $9,
            total_views = $10,
            last_activity_at = NOW(),
            updated_at = NOW()
        WHERE user_address = $1
        "#,
    )
    .bind(&prefs.user_address)
    .bind(prefs.snap_affinity)
    .bind(prefs.art_affinity)
    .bind(prefs.music_affinity)
    .bind(prefs.vid_affinity)
    .bind(&tag_prefs_json)
    .bind(&creator_prefs_json)
    .bind(prefs.total_likes)
    .bind(prefs.total_purchases)
    .bind(prefs.total_views)
    .execute(executor)
    .await?;

    Ok(())
}

// ── Once or many ──────────────────────────────────────────────────────────────

/// A listen or a watch of the same work by the same person counts again only after this long: below it, it is the same play
/// (a loop, a double send).
pub const PLAY_WINDOW_SECS: u32 = 3600;

/// How often one person's same action on one work is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    /// Ever. The indexer's `user_interactions_once_idx` holds these to one row.
    Once,
    /// Again once the last one is this old.
    After(u32),
    /// Every time.
    Always,
}

/// The rule, and the only statement of it in this repo. The indexer's index (migration 20270101000040, which owns the table)
/// names the actions that are not `Once`; a new action type does not compile until it is placed here.
pub fn repeat_of(kind: InteractionType) -> Repeat {
    use InteractionType as T;
    match kind {
        T::View => Repeat::Always,
        T::Listen | T::VidWatch => Repeat::After(PLAY_WINDOW_SECS),
        T::Like | T::Unlike | T::Comment | T::Purchase | T::Share | T::Save | T::Unsave | T::NotInterested => Repeat::Once,
    }
}

// ── Public async API ──────────────────────────────────────────────────────────

/// Load (or create) preferences for `user_address`, with an optional Redis
/// read-ahead and write-through.
///
/// Pass `cache = Some(c)` from every hot path (engine feeds) so the DB is
/// only hit on a cold start or after an invalidation.  Pass `cache = None`
/// from paths that don't hold a `RecCache` handle (e.g. admin endpoints,
/// onboarding seeding).
///
/// Cache contract:
/// - Hit: return immediately without a DB round-trip.
/// - Miss: load from DB, write through to Redis, return.
/// - Error reading cache: silently fall through to DB (cache is best-effort).
pub async fn get_or_create_preferences(
    pool: &PgPool,
    cache: Option<&RecCache>,
    user_address: &str,
) -> Result<UserPreferences> {
    let normalized = user_address.to_lowercase();

    // Fast path: Redis hit.
    if let Some(c) = cache {
        if let Some(prefs) = c.get_user_prefs::<UserPreferences>(&normalized).await {
            return Ok(prefs);
        }
    }

    let result = sqlx::query_as::<_, PreferencesRow>(
        r#"
        SELECT
            user_address,
            snap_affinity::real, art_affinity::real, music_affinity::real, vid_affinity::real,
            tag_preferences, creator_preferences, total_likes, total_purchases, total_views
        FROM user_preferences
        WHERE user_address = $1
        "#,
    )
    .bind(&normalized)
    .fetch_optional(pool)
    .await?;

    // BUG-004: corrupt JSON must surface as an Err so callers can decide
    // whether to repair the row.  Silently returning empty defaults hides
    // data corruption and causes the engine to overwrite good data with
    // zero-weight profiles on the next preferences write.
    let prefs = match result {
        Some(row) => row_to_prefs(row)?,
        None => {
            // Create new preferences with defaults
            let prefs = UserPreferences {
                user_address: normalized.clone(),
                ..Default::default()
            };

            let tag_prefs_json = serde_json::to_value(&prefs.tag_preferences)?;
            let creator_prefs_json = serde_json::to_value(&prefs.creator_preferences)?;

            sqlx::query(
                r#"
                INSERT INTO user_preferences
                    (id, user_address, snap_affinity, art_affinity, music_affinity, vid_affinity,
                     tag_preferences, creator_preferences, total_likes, total_purchases, total_views,
                     last_activity_at, inserted_at, updated_at)
                VALUES
                    (gen_random_uuid(), $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW(), NOW(), NOW())
                ON CONFLICT (user_address) DO NOTHING
                "#
            )
            .bind(&normalized)
            .bind(prefs.snap_affinity)
            .bind(prefs.art_affinity)
            .bind(prefs.music_affinity)
            .bind(prefs.vid_affinity)
            .bind(&tag_prefs_json)
            .bind(&creator_prefs_json)
            .bind(prefs.total_likes)
            .bind(prefs.total_purchases)
            .bind(prefs.total_views)
            .execute(pool)
            .await?;

            // Re-SELECT after INSERT: if ON CONFLICT DO NOTHING was a no-op (concurrent
            // insert race), the in-memory default would be cached to Redis for 300s,
            // poisoning the profile with zeros. Always read what is actually in the DB.
            match sqlx::query_as::<_, PreferencesRow>(
                r#"
                SELECT
                    user_address,
                    snap_affinity::real, art_affinity::real, music_affinity::real, vid_affinity::real,
                    tag_preferences, creator_preferences, total_likes, total_purchases, total_views
                FROM user_preferences
                WHERE user_address = $1
                "#,
            )
            .bind(&normalized)
            .fetch_optional(pool)
            .await?
            {
                Some(row) => row_to_prefs(row)?,
                None => prefs,
            }
        }
    };

    // Write-through: populate Redis so subsequent requests in the same TTL
    // window skip the DB entirely.
    if let Some(c) = cache {
        c.set_user_prefs(&normalized, &prefs).await;
    }

    Ok(prefs)
}

/// Records a user interaction and updates preferences. `false` when it was a repeat that does not count (see [`repeat_of`]).
/// `pool` is the database that holds `user_interactions` and that feeds are read from (the Elixir DB).
/// Pass `cache` to invalidate the stale prefs key immediately after the DB write —
/// the next recommendation query will then load fresh weights on the first request.
pub async fn record_interaction(
    pool: &IndexerDb,
    event: InteractionEvent,
    cache: Option<&RecCache>,
) -> Result<bool> {
    // 1. The row and the taste it teaches, together or not at all: a row without its taste update would make every
    //    retry look like a repeat. The row goes first: it decides whether anything counts, and a repeat then never
    //    waits for the person's taste row. `rebuild_one` and the decay lock only the taste row, so no two of them can
    //    hold what the other needs.
    let mut tx = pool.begin().await?;
    if !insert_interaction(&mut tx, &event).await? {
        // A repeat that does not count was already applied; applying preference and
        // cache effects again would count it every time the same button is pressed.
        // The client still gets a normal success response (see api/interaction.rs).
        // Rolled back here, not on drop, so the play's lock is free when we answer.
        tx.rollback().await?;
        return Ok(false);
    }
    update_preferences_from_interaction(&mut tx, &event).await?;
    tx.commit().await?;

    // 2. The cached feed is now stale. DIRTY-PLUS-DEBOUNCE (cache/dirty.rs): mark it dirty (one SET NX) and let the
    //    next feed read purge and recompute once the mark is `rec_dirty_debounce_secs()` old, so a burst of
    //    interactions costs one recompute instead of one per event. Without Redis (nowhere to keep the mark), or with
    //    the debounce set to 0, purge now: the previous delete-on-every-event behaviour, both tiers together.
    let normalized_addr = event.user_address.to_lowercase();
    let deferred = cache.is_some() && rec_dirty_debounce_secs() > 0;
    if deferred {
        if let Some(cache) = cache {
            cache.mark_recs_dirty(&normalized_addr).await;
        }
    } else {
        purge_user_recommendation_caches(pool, cache, &normalized_addr).await;
    }

    // The session-recency signal is appended at once either way, so what the person just did counts immediately.
    // Only positive interactions drive it — negative weight events (Unlike, NotInterested) should not promote
    // tags/creators.
    if let Some(cache) = cache {
        let w = interaction_weight(&event);
        if w > 0.0 {
            cache.append_session_signal(&normalized_addr, session_signal_of(&event, w)).await;
        }
    }

    info!(
        "📊 Recorded {} interaction: user={}, nft={}",
        event.interaction_type, event.user_address, event.nft_id
    );

    Ok(true)
}

/// The session-recency signal an event contributes (tags, creator, weight, now).
pub(crate) fn session_signal_of(event: &InteractionEvent, weight: f32) -> super::cache::SessionSignal {
    let ts_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    super::cache::SessionSignal {
        tags: event.nft_tags.iter().map(|s| crate::recommendation::tag_interner::intern_tag(s.as_str())).collect(),
        creator: event.nft_creator_address.as_deref().map(|s| s.into()),
        interaction_weight: weight,
        ts_unix,
    }
}

/// Purge a user's cached preferences and recommendation results from BOTH tiers (Redis, then the SQL
/// `recommendation_cache` row: both must agree or stale recs leak through). Called at once by the legacy
/// delete-on-every-event mode and, after the debounce, by the feed read that finds the dirty mark due.
pub(crate) async fn purge_user_recommendation_caches(pool: &PgPool, cache: Option<&RecCache>, user_address: &str) {
    let addr = user_address.to_lowercase();
    if let Some(cache) = cache {
        cache.delete_user_prefs(&addr).await;
        cache.delete_recommendations(&addr).await;
    }
    if let Err(e) = sqlx::query("DELETE FROM recommendation_cache WHERE user_address = $1")
        .bind(&addr)
        .execute(pool)
        .await
    {
        warn!("Failed to invalidate recommendation cache for {}: {}", user_address, e);
        metrics::counter!("pref_cache_invalidation_failures_total").increment(1);
    }
}

/// Returns `true` if a row was inserted, `false` if this repeat does not count:
/// the caller then skips the interaction's effects (see `record_interaction`).
async fn insert_interaction(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, event: &InteractionEvent) -> Result<bool> {
    let nft_uuid = Uuid::parse_str(&event.nft_id)
        .map_err(|_| anyhow::anyhow!("Invalid UUID in nft_id: {}", event.nft_id))?;
    let user = event.user_address.to_lowercase();
    let kind = event.interaction_type.to_string();

    // A caller-supplied event_id is the idempotency key for a replayed Kafka
    // message or follower row; API calls have none and get a fresh one.
    let event_id = event
        .event_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    if let Repeat::After(secs) = repeat_of(event.interaction_type) {
        // Two sends of one play arrive together: the lock makes the second see the first.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{user}:{nft_uuid}:{kind}"))
            .execute(&mut **tx)
            .await?;
        let recent: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM user_interactions \
             WHERE user_address = $1 AND nft_id = $2 AND interaction_type = $3 \
             AND created_at > NOW() - make_interval(secs => $4))",
        )
        .bind(&user)
        .bind(nft_uuid)
        .bind(&kind)
        .bind(f64::from(secs))
        .fetch_one(&mut **tx)
        .await?;
        if recent {
            return Ok(false);
        }
    }

    // No conflict target: the event_id index and the once-per-work index both
    // mean "already recorded", and neither is an error.
    let result = sqlx::query(
        r#"
        INSERT INTO user_interactions
            (id, event_id, user_address, nft_id, interaction_type, view_duration_ms, source,
             nft_contract_type, nft_creator_address, nft_tags, pct_played, created_at)
        VALUES
            (gen_random_uuid(), $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW())
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(&event_id)
    .bind(&user)
    .bind(nft_uuid)
    .bind(&kind)
    .bind(event.view_duration_ms)
    .bind(&event.source)
    .bind(&event.nft_contract_type)
    .bind(&event.nft_creator_address)
    .bind(&event.nft_tags)
    .bind(event.pct_played)
    .execute(&mut **tx)
    .await?;

    Ok(result.rows_affected() > 0)
}

async fn update_preferences_from_interaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &InteractionEvent,
) -> Result<()> {
    let normalized = event.user_address.to_lowercase();

    // FIX new-user-prefs-update-race: use the helper that re-SELECTs after
    // INSERT so the FOR UPDATE lock is always held on the committed row,
    // regardless of which concurrent transaction won the insert race.
    let mut prefs = load_or_insert_prefs_for_update(tx, &normalized).await?;

    apply_interaction_to_prefs(&mut prefs, event, EvictionPolicy::default());

    // FIX update-prefs-sql-duplication: delegate to the shared helper so the
    // UPDATE query text lives in exactly one place.
    save_preferences(&mut **tx, &prefs).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::model::InteractionType;

    // Real bug, caught live 2026-09-22: a repeat like/comment/save on the same
    // content crashed POST /api/v1/interactions with a bare 500 — Postgres
    // rejected the insert on `user_interactions_dedupe_idx` (UNIQUE
    // (user_address, nft_id, interaction_type) for every type except "view"),
    // which the old `ON CONFLICT (event_id)` clause never targeted at all
    // (API-sourced calls always pass a fresh random event_id, so that specific
    // conflict target could never actually fire for them). This asserts the
    // fix: a duplicate signal is a graceful no-op, not an error, and doesn't
    // double-count the user's preferences the second time.
    #[tokio::test]
    async fn record_interaction_is_idempotent_for_a_repeat_like() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else { return };
        let pool = PgPool::connect(&database_url).await.expect("connect");

        let user_address = format!("0x{}", Uuid::new_v4().simple());
        let nft_id = Uuid::new_v4();

        sqlx::query(
            r#"
            INSERT INTO nfts (id, contract_address, contract_type, creator_address, owner_address, inserted_at, updated_at)
            VALUES ($1, '0xtestcontracttesttesttesttesttesttest', 'art', $2, $2, NOW(), NOW())
            "#,
        )
        .bind(nft_id)
        .bind(&user_address)
        .execute(&pool)
        .await
        .expect("insert test nft");

        let make_event = || InteractionEvent {
            user_address: user_address.clone(),
            nft_id: nft_id.to_string(),
            interaction_type: InteractionType::Like,
            view_duration_ms: None,
            pct_played: None,
            source: None,
            nft_contract_type: None,
            nft_creator_address: None,
            nft_tags: vec![],
            tag_enrichment: Default::default(),
            event_id: None,
        };

        let first = record_interaction(&IndexerDb::from_pool(pool.clone()), make_event(), None).await;
        assert!(first.is_ok(), "first like should succeed: {:?}", first);

        let second = record_interaction(&IndexerDb::from_pool(pool.clone()), make_event(), None).await;
        assert!(
            second.is_ok(),
            "a repeat like must no-op, not error: {:?}",
            second
        );

        let prefs_after: (i32,) = sqlx::query_as(
            "SELECT total_likes FROM user_preferences WHERE user_address = $1",
        )
        .bind(user_address.to_lowercase())
        .fetch_one(&pool)
        .await
        .expect("load prefs");
        assert_eq!(
            prefs_after.0, 1,
            "the duplicate must not double-count total_likes"
        );

        let row_count: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM user_interactions WHERE user_address = $1 AND nft_id = $2",
        )
        .bind(user_address.to_lowercase())
        .bind(nft_id)
        .fetch_one(&pool)
        .await
        .expect("count rows");
        assert_eq!(row_count.0, 1, "the duplicate must not insert a second row");

        // Cleanup — this test writes real rows to whatever DATABASE_URL points at.
        sqlx::query("DELETE FROM user_preferences WHERE user_address = $1")
            .bind(user_address.to_lowercase())
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM nfts WHERE id = $1")
            .bind(nft_id)
            .execute(&pool)
            .await
            .ok();
    }

    #[test]
    fn only_views_listens_and_watches_repeat() {
        use InteractionType as T;
        let repeating: Vec<String> = [T::View, T::Listen, T::VidWatch, T::Like, T::Unlike, T::Comment, T::Purchase, T::Share, T::Save, T::Unsave, T::NotInterested]
            .into_iter()
            .filter(|k| repeat_of(*k) != Repeat::Once)
            .map(|k| k.to_string())
            .collect();
        // The indexer's once index is `WHERE interaction_type NOT IN` exactly these.
        assert_eq!(repeating, ["view", "listen", "vid_watch"]);
    }

    /// A user, a work and a pool, or nothing without DATABASE_URL (the indexer's tables are enough).
    async fn live() -> Option<(PgPool, String, Uuid)> {
        let url = std::env::var("DATABASE_URL").ok()?;
        let pool = PgPool::connect(&url).await.expect("connect");
        let user = format!("0x{}", Uuid::new_v4().simple());
        let work = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO nfts (id, contract_address, contract_type, creator_address, owner_address, inserted_at, updated_at) \
             VALUES ($1, '0xrecorderrepeattestrecorderrepeattest0', 'music', $2, $2, NOW(), NOW())",
        )
        .bind(work)
        .bind(&user)
        .execute(&pool)
        .await
        .expect("insert work");
        Some((pool, user, work))
    }

    fn event(user: &str, work: Uuid, kind: InteractionType) -> InteractionEvent {
        InteractionEvent {
            user_address: user.to_string(),
            nft_id: work.to_string(),
            interaction_type: kind,
            view_duration_ms: Some(40_000),
            pct_played: Some(0.5),
            source: None,
            nft_contract_type: Some("music".to_string()),
            nft_creator_address: None,
            nft_tags: vec![],
            tag_enrichment: Default::default(),
            event_id: None,
        }
    }

    async fn play(pool: &PgPool, user: &str, work: Uuid, kind: InteractionType) {
        record_interaction(&IndexerDb::from_pool(pool.clone()), event(user, work, kind), None).await.expect("record");
    }

    async fn rows(pool: &PgPool, user: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM user_interactions WHERE user_address = $1")
            .bind(user)
            .fetch_one(pool)
            .await
            .expect("count")
    }

    async fn a_day_passes(pool: &PgPool, user: &str) {
        sqlx::query("UPDATE user_interactions SET created_at = created_at - INTERVAL '1 day' WHERE user_address = $1")
            .bind(user)
            .execute(pool)
            .await
            .expect("age rows");
    }

    async fn clean(pool: &PgPool, user: &str, work: Uuid) {
        for sql in ["DELETE FROM user_interactions WHERE user_address = $1", "DELETE FROM user_preferences WHERE user_address = $1"] {
            sqlx::query(sql).bind(user).execute(pool).await.ok();
        }
        sqlx::query("DELETE FROM nfts WHERE id = $1").bind(work).execute(pool).await.ok();
    }

    #[tokio::test]
    async fn a_play_counts_again_on_another_day_and_a_double_send_once() {
        for kind in [InteractionType::Listen, InteractionType::VidWatch] {
            let Some((pool, user, work)) = live().await else { return };
            tokio::join!(play(&pool, &user, work, kind), play(&pool, &user, work, kind));
            assert_eq!(rows(&pool, &user).await, 1, "{kind}: two sends of one play");
            a_day_passes(&pool, &user).await;
            play(&pool, &user, work, kind).await;
            assert_eq!(rows(&pool, &user).await, 2, "{kind}: a play on another day");
            clean(&pool, &user, work).await;
        }
    }

    /// The taste update fails after the row went in: nothing may stay behind, or the retry looks like a repeat.
    #[tokio::test]
    async fn a_failed_taste_update_leaves_nothing_so_the_retry_counts() {
        for kind in [InteractionType::Like, InteractionType::Listen] {
            let Some((pool, user, work)) = live().await else { return };
            let taste = |json: &'static str| {
                sqlx::query(
                    "INSERT INTO user_preferences (user_address, tag_preferences) VALUES ($1, $2::jsonb) \
                     ON CONFLICT (user_address) DO UPDATE SET tag_preferences = EXCLUDED.tag_preferences",
                )
                .bind(user.clone())
                .bind(json)
                .execute(&pool)
            };
            taste("[1]").await.expect("unreadable taste");
            assert!(record_interaction(&IndexerDb::from_pool(pool.clone()), event(&user, work, kind), None).await.is_err());
            assert_eq!(rows(&pool, &user).await, 0, "{kind}: the row outlived the failed taste update");

            taste("{}").await.expect("readable again");
            assert!(record_interaction(&IndexerDb::from_pool(pool.clone()), event(&user, work, kind), None).await.expect("retry"), "{kind}: the retry must count");
            assert_eq!(rows(&pool, &user).await, 1);
            let affinity: f32 = sqlx::query_scalar("SELECT music_affinity FROM user_preferences WHERE user_address = $1")
                .bind(&user)
                .fetch_one(&pool)
                .await
                .expect("taste");
            assert!(affinity > 0.5, "{kind}: the taste was not learned ({affinity})");
            clean(&pool, &user, work).await;
        }
    }

    /// A repeat that does not count must let go of the lock: a pool of one connection would wait on itself.
    #[tokio::test]
    async fn a_repeat_that_does_not_count_frees_its_lock() {
        let Some((pool, user, work)) = live().await else { return };
        play(&pool, &user, work, InteractionType::Listen).await;
        let one = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("DATABASE_URL").unwrap())
            .await
            .expect("connect");
        assert!(!record_interaction(&IndexerDb::from_pool(one.clone()), event(&user, work, InteractionType::Listen), None).await.expect("repeat"));
        let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{user}:{work}:listen"))
            .fetch_one(&pool)
            .await
            .expect("try lock");
        assert!(free, "the repeat still holds the play's lock");
        clean(&pool, &user, work).await;
    }

    #[tokio::test]
    async fn a_like_counts_once_however_far_apart() {
        let Some((pool, user, work)) = live().await else { return };
        tokio::join!(play(&pool, &user, work, InteractionType::Like), play(&pool, &user, work, InteractionType::Like));
        a_day_passes(&pool, &user).await;
        play(&pool, &user, work, InteractionType::Like).await;
        assert_eq!(rows(&pool, &user).await, 1);
        clean(&pool, &user, work).await;
    }

    #[tokio::test]
    async fn preferences_rebuild_from_a_history_that_holds_a_play() {
        let Some((pool, user, work)) = live().await else { return };
        play(&pool, &user, work, InteractionType::Listen).await;
        rebuild_user_preferences(&pool, None, &user).await.expect("rebuild");
        clean(&pool, &user, work).await;
    }
}
