//! Works for the live tests (those that run only with DATABASE_URL, a scratch database holding the indexer's and this
//! service's tables): one `nfts` row and its `nft_features` row.

use sqlx::PgPool;
use uuid::Uuid;

use super::schema_consts::sanitize_genre_slug;

const CONTRACT: &str = "0x3434343434343434343434343434343434343434";

/// A live original work of one type by `creator`, `age_days` old, tagged with its genre's slug.
pub(crate) async fn insert(pool: &PgPool, contract_type: &str, creator: &str, genre: &str, age_days: i32) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO nfts (id, contract_address, contract_type, creator_address, owner_address, genre, is_original, \
                           creation_time, inserted_at, updated_at) \
         VALUES ($1, $2, $3, LOWER($4), LOWER($4), $5, true, \
                 NOW() - make_interval(days => $6), NOW() - make_interval(days => $6), NOW())",
    )
    .bind(id)
    .bind(CONTRACT)
    .bind(contract_type)
    .bind(creator)
    .bind(genre)
    .bind(age_days)
    .execute(pool)
    .await
    .expect("insert work");
    let tags: Vec<String> = sanitize_genre_slug(genre).into_iter().collect();
    sqlx::query(
        "INSERT INTO nft_features (nft_id, contract_address, token_id, tags) VALUES ($1, $2, 0, $3) \
         ON CONFLICT (nft_id) DO UPDATE SET tags = EXCLUDED.tags",
    )
    .bind(id)
    .bind(CONTRACT)
    .bind(tags)
    .execute(pool)
    .await
    .expect("insert features");
    id
}

pub(crate) async fn remove(pool: &PgPool, ids: &[Uuid]) {
    for delete in [
        "DELETE FROM user_interactions WHERE nft_id = ANY($1)",
        "DELETE FROM nft_features WHERE nft_id = ANY($1)",
    ] {
        sqlx::query(delete)
            .bind(ids)
            .execute(pool)
            .await
            .expect("remove rows");
    }
    sqlx::query("DELETE FROM nfts WHERE id = ANY($1)").bind(ids).execute(pool).await.expect("remove works");
}
