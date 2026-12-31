//! Async Postgres persistence for NFT features.
//!
//! All SQL lives here; `feature_extractor` holds the types and the tag rule.
//! `nft_features` lives beside `nfts` in the indexer's database.

use anyhow::Result;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use super::cache::RecCache;
use super::feature_extractor::{feature_tags, NftFeatures};
use crate::token_id::TokenId;

// ── Private DB row ────────────────────────────────────────────────────────────

#[derive(Debug, sqlx::FromRow)]
struct FeaturesRow {
    nft_id: Uuid,
    contract_address: String,
    // Selected as `token_id::text` and decoded through TokenId's validation:
    // the column is numeric(78,0) (bigint before migration 018), never an i64.
    token_id: TokenId,
    tags: Option<Vec<String>>,
    primary_color: Option<String>,
    style: Option<String>,
    mood: Option<String>,
    genre: Option<String>,
    engagement_score: f32,
    trending_score: f32,
    quality_score: f32,
}

fn row_to_model(row: FeaturesRow) -> NftFeatures {
    NftFeatures {
        nft_id: row.nft_id.to_string(),
        contract_address: row.contract_address,
        token_id: row.token_id,
        tags: row.tags.unwrap_or_default(),
        primary_color: row.primary_color,
        style: row.style,
        mood: row.mood,
        genre: row.genre,
        engagement_score: row.engagement_score,
        trending_score: row.trending_score,
        quality_score: row.quality_score,
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Works read at a time by [`fill_features`].
const FILL_BATCH: i64 = 500;

#[derive(sqlx::FromRow)]
struct WorkRow {
    id: Uuid,
    contract_address: String,
    token_id: Option<TokenId>,
    genre: Option<String>,
    genres: Vec<String>,
    stored: Option<Vec<String>>,
}

/// Give every original work its `nft_features` row, from `nfts`, under the work's own id. The only writer of those rows
/// (the score jobs below update them), on the database that holds `nfts` and that feeds read.
///
/// Fills what is missing, old works included, and follows a genre edited in the last two days. Runs before the score
/// jobs, so nothing has to announce a new work. Returns how many rows were written.
pub async fn fill_features(pool: &PgPool, cache: Option<&RecCache>) -> Result<u64> {
    fill_in_batches(pool, cache, FILL_BATCH).await
}

async fn fill_in_batches(pool: &PgPool, cache: Option<&RecCache>, batch: i64) -> Result<u64> {
    let mut written = 0;
    let mut after = Uuid::nil();
    loop {
        let works: Vec<WorkRow> = sqlx::query_as(
            "SELECT n.id, n.contract_address, n.token_id::text AS token_id, n.genre, \
                    COALESCE(n.genres::text[], '{}') AS genres, f.tags AS stored \
             FROM nfts n LEFT JOIN nft_features f ON f.nft_id = n.id \
             WHERE n.id > $1 AND n.is_original = true AND n.is_deleted = false \
               AND (f.nft_id IS NULL OR n.updated_at > (NOW() AT TIME ZONE 'UTC') - INTERVAL '2 days') \
             ORDER BY n.id LIMIT $2",
        )
        .bind(after)
        .bind(batch)
        .fetch_all(pool)
        .await?;
        let Some(last) = works.last() else { break };
        after = last.id;
        let full = works.len() as i64 == batch;

        let mut retagged: Vec<Uuid> = Vec::new();
        let mut rows: Vec<serde_json::Value> = Vec::with_capacity(works.len());
        for work in works {
            let tags = feature_tags(work.genre.as_deref(), &work.genres);
            match work.stored {
                Some(stored) if stored == tags => continue,
                Some(_) => retagged.push(work.id),
                None => {}
            }
            rows.push(serde_json::json!({
                "id": work.id,
                "contract": work.contract_address,
                // A draft has no token yet: the same "0" the feeds show for one.
                "token": work.token_id.unwrap_or_else(TokenId::draft),
                "tags": tags,
            }));
        }
        if !rows.is_empty() {
            // The cast cuts an over-long address instead of failing the whole batch on it.
            written += sqlx::query(
                "INSERT INTO nft_features (nft_id, contract_address, token_id, tags) \
                 SELECT (w->>'id')::uuid, (w->>'contract')::varchar(42), (w->>'token')::numeric, \
                        ARRAY(SELECT jsonb_array_elements_text(w->'tags')) \
                 FROM jsonb_array_elements($1::jsonb) AS w \
                 ON CONFLICT (nft_id) DO UPDATE SET tags = EXCLUDED.tags, updated_at = NOW()",
            )
            .bind(serde_json::Value::Array(rows))
            .execute(pool)
            .await?
            .rows_affected();
        }
        if let Some(cache) = cache {
            for id in retagged {
                cache.delete_nft_features(&id.to_string()).await;
            }
        }
        if !full {
            break;
        }
    }
    if written > 0 {
        info!("🏷️ Wrote the features of {written} works");
    }
    Ok(written)
}

/// Batch-fetch `NftFeatures` for many NFTs in one SQL query — eliminates N+1.
///
/// Returns only entries that exist in `nft_features`; missing IDs are absent.
pub async fn get_features_batch(pool: &PgPool, nft_ids: &[Uuid]) -> Result<Vec<NftFeatures>> {
    if nft_ids.is_empty() {
        return Ok(vec![]);
    }

    let rows: Vec<FeaturesRow> = sqlx::query_as::<_, FeaturesRow>(
        r#"
        SELECT nft_id, contract_address, token_id::text AS token_id, tags, primary_color,
               style, mood, genre,
               engagement_score::real, trending_score::real, quality_score::real
        FROM nft_features
        WHERE nft_id = ANY($1)
        "#,
    )
    .bind(nft_ids)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(row_to_model).collect())
}

/// Recompute engagement scores for all NFTs (run periodically).
///
/// Formula: LN(1 + weighted_raw) / 5.0, clamped to [0, 1].
/// Zero-engagement items score 0.0 (not 0.5 from old sigmoid).
/// Saturation ~150 weighted interactions (LN(151) / 5.0 ≈ 1.0).
/// Weights: likes×1, buys×3, comments×0.5.
pub async fn update_engagement_scores(pool: &PgPool) -> Result<u64> {
    let result = sqlx::query(
        r#"
        UPDATE nft_features f SET
            engagement_score = LEAST(1.0::double precision,
                LN(1.0 + (
                    COALESCE(n.likes_count, 0)::double precision +
                    COALESCE(n.buys_count, 0)::double precision * 3.0 +
                    COALESCE(n.comments_count, 0)::double precision * 0.5
                )) / 5.0
            ),
            updated_at = NOW()
        FROM nfts n
        WHERE f.nft_id = n.id
        "#,
    )
    .execute(pool)
    .await?;

    info!("📊 Updated engagement scores for {} NFTs", result.rows_affected());
    Ok(result.rows_affected())
}

/// Recompute trending scores from recent interactions (run hourly).
///
/// CTE + LEFT JOIN replaces the old correlated subquery that held a write
/// lock on the entire `nft_features` table per row. Single GROUP BY over
/// `user_interactions` once; covering index on (nft_id, created_at) avoids
/// the sequential scan (migration 007).
pub async fn update_trending_scores(pool: &PgPool) -> Result<u64> {
    let result = sqlx::query(
        r#"
        -- One person counts once per action on a work, at their latest: a play
        -- repeated over days stays fresh without outweighing other people.
        WITH latest AS (
            SELECT nft_id, interaction_type, MAX(created_at) AS created_at
            FROM user_interactions
            WHERE created_at > NOW() - INTERVAL '7 days'
            GROUP BY nft_id, user_address, interaction_type
        ),
        recent_scores AS (
            SELECT
                nft_id,
                SUM(
                    CASE interaction_type
                        WHEN 'like'     THEN 1.0
                        WHEN 'purchase' THEN 3.0
                        WHEN 'view'     THEN 0.1
                        -- Turning a work away is not popularity.
                        WHEN 'not_interested' THEN 0.0
                        WHEN 'unlike'   THEN 0.0
                        WHEN 'unsave'   THEN 0.0
                        ELSE 0.5
                    END * EXP(-EXTRACT(EPOCH FROM (NOW() - created_at)) / 86400.0)
                ) AS raw_score
            FROM latest
            GROUP BY nft_id
        )
        UPDATE nft_features f
        SET trending_score = LEAST(1.0::double precision,
                LN(1.0 + COALESCE(s.raw_score, 0.0)) / LN(301.0)
            ),
            updated_at = NOW()
        FROM nft_features AS base
        LEFT JOIN recent_scores s ON s.nft_id = base.nft_id
        WHERE f.nft_id = base.nft_id
        "#,
    )
    .execute(pool)
    .await?;

    info!("📈 Updated trending scores for {} NFTs", result.rows_affected());
    Ok(result.rows_affected())
}

#[cfg(test)]
mod fill_tests {
    //! Live (run only with DATABASE_URL).
    use super::*;
    use crate::recommendation::candidate_repository::list_affinity_candidates;

    /// A fill takes every work it finds, so the other test's too.
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Only the `nfts` row, as the indexer writes it: a draft, with no token yet.
    async fn work_alone(pool: &PgPool, genre: &str, token: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO nfts (id, token_id, contract_address, contract_type, creator_address, owner_address, genre, genres, \
                               is_original, creation_time, inserted_at, updated_at) \
             VALUES ($1, $2::numeric, '0x3535353535353535353535353535353535353535', 'music', '0xmaker', '0xmaker', $3, \
                     ARRAY[$3], true, NOW() - INTERVAL '90 days', NOW() - INTERVAL '90 days', NOW() - INTERVAL '90 days')",
        )
        .bind(id)
        .bind(token)
        .bind(genre)
        .execute(pool)
        .await
        .expect("insert work");
        id
    }

    /// A genre no other work has, short enough to be a tag whole.
    fn own_word(start: &str) -> String {
        format!("{start}{}", &Uuid::new_v4().simple().to_string()[..12])
    }

    async fn found_by_tag(pool: &PgPool, tag: &str) -> Vec<String> {
        list_affinity_candidates(pool, &[tag.to_string()], &[], None, 50)
            .await
            .expect("candidates")
            .into_iter()
            .filter_map(|c| c.id)
            .collect()
    }

    #[tokio::test]
    async fn a_work_alone_gets_its_features_and_is_found() {
        let Ok(url) = std::env::var("DATABASE_URL") else { return };
        let _alone = ONE_AT_A_TIME.lock().await;
        let pool = PgPool::connect(&url).await.expect("connect");
        let word = own_word("fill");
        let draft = work_alone(&pool, &word.to_uppercase(), None).await;
        // A copy's id: past what an i64 holds, and new each run.
        let token_id = (Uuid::new_v4().as_u128() | 1 << 100).to_string();
        let minted = work_alone(&pool, &word, Some(&token_id)).await;
        assert!(found_by_tag(&pool, &word).await.is_empty(), "the pool that joins features cannot see them yet");

        // Two at a time: the pages must meet.
        assert!(fill_in_batches(&pool, None, 2).await.expect("fill") >= 2);

        let found = found_by_tag(&pool, &word).await;
        assert!(found.contains(&draft.to_string()) && found.contains(&minted.to_string()), "{found:?}");
        let rows = get_features_batch(&pool, &[draft, minted]).await.expect("rows");
        let token = |id: Uuid| rows.iter().find(|r| r.nft_id == id.to_string()).expect("row").token_id.as_str().to_string();
        assert_eq!((token(draft), token(minted)), ("0".to_string(), token_id));
        crate::recommendation::test_works::remove(&pool, &[draft, minted]).await;
    }

    #[tokio::test]
    async fn an_edited_genre_is_followed_and_the_scores_stay() {
        let Ok(url) = std::env::var("DATABASE_URL") else { return };
        let _alone = ONE_AT_A_TIME.lock().await;
        let pool = PgPool::connect(&url).await.expect("connect");
        let (old, new) = (own_word("old"), own_word("new"));
        let work = work_alone(&pool, &old, None).await;
        fill_features(&pool, None).await.expect("fill");
        sqlx::query("UPDATE nft_features SET quality_score = 0.9 WHERE nft_id = $1").bind(work).execute(&pool).await.expect("score");
        sqlx::query("UPDATE nfts SET genre = $2, genres = ARRAY[$2], updated_at = NOW() AT TIME ZONE 'UTC' WHERE id = $1")
            .bind(work)
            .bind(&new)
            .execute(&pool)
            .await
            .expect("edit");

        fill_features(&pool, None).await.expect("fill again");

        assert!(found_by_tag(&pool, &old).await.is_empty());
        assert_eq!(found_by_tag(&pool, &new).await, [work.to_string()]);
        let rows = get_features_batch(&pool, &[work]).await.expect("row");
        assert!((rows[0].quality_score - 0.9).abs() < 1e-6, "a new tag must not reset the scores");
        crate::recommendation::test_works::remove(&pool, &[work]).await;
    }
}

#[cfg(test)]
mod trending_tests {
    use super::*;

    // Live (runs only with DATABASE_URL).
    #[tokio::test]
    async fn turning_a_work_away_does_not_make_it_trend() {
        let Ok(url) = std::env::var("DATABASE_URL") else { return };
        let pool = PgPool::connect(&url).await.expect("connect");
        let creator = "0xcccccccccccccccccccccccccccccccccccccccc";
        let rejected = crate::recommendation::test_works::insert(&pool, "art", creator, "moss", 0).await;
        let liked = crate::recommendation::test_works::insert(&pool, "art", creator, "moss", 0).await;
        for (nft, kind) in [(rejected, "not_interested"), (rejected, "unlike"), (rejected, "unsave"), (liked, "like")] {
            sqlx::query(
                "INSERT INTO user_interactions (event_id, user_address, nft_id, interaction_type) \
                 VALUES (gen_random_uuid()::text, $1, $2, $3)",
            )
            .bind(creator)
            .bind(nft)
            .bind(kind)
            .execute(&pool)
            .await
            .expect("interaction");
        }

        update_trending_scores(&pool).await.expect("trending");

        let score = |id: Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, f32>("SELECT trending_score::real FROM nft_features WHERE nft_id = $1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .expect("score")
            }
        };
        assert_eq!(score(rejected).await, 0.0);
        assert!(score(liked).await > 0.0);
        crate::recommendation::test_works::remove(&pool, &[rejected, liked]).await;
    }

    #[tokio::test]
    async fn one_person_counts_once_per_action_at_their_latest() {
        let Ok(url) = std::env::var("DATABASE_URL") else { return };
        let pool = PgPool::connect(&url).await.expect("connect");
        let creator = "0xcccccccccccccccccccccccccccccccccccccccc";
        let replayed = crate::recommendation::test_works::insert(&pool, "music", creator, "moss", 0).await;
        let heard = crate::recommendation::test_works::insert(&pool, "music", creator, "moss", 0).await;
        for (nft, days_ago) in [(replayed, 0), (replayed, 1), (replayed, 2), (heard, 0)] {
            sqlx::query(
                "INSERT INTO user_interactions (event_id, user_address, nft_id, interaction_type, created_at) \
                 VALUES (gen_random_uuid()::text, $1, $2, 'listen', NOW() - make_interval(days => $3))",
            )
            .bind(creator)
            .bind(nft)
            .bind(days_ago)
            .execute(&pool)
            .await
            .expect("interaction");
        }

        update_trending_scores(&pool).await.expect("trending");

        let score = |id: Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, f32>("SELECT trending_score::real FROM nft_features WHERE nft_id = $1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .expect("score")
            }
        };
        assert!((score(replayed).await - score(heard).await).abs() < 0.001, "one person's replays must not outweigh one play");
        crate::recommendation::test_works::remove(&pool, &[replayed, heard]).await;
    }
}
