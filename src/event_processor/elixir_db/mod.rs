// ElixirDb adapter — the single place that knows the Elixir DB schema.
// All cross-DB SQL for the event processor lives here; callers receive domain types.

use crate::error::{Error, Result};
use crate::recommendation::features::genre_slugs;
use crate::token_id::TokenId;
use crate::database::IndexerDb;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

/// POOL-005: Single combined query — contract/token lookup + metadata in one round-trip.
///
/// Handlers that previously called `lookup_nft_uuid` then `nft_metadata` can use this
/// instead to save one DB round-trip per event.
#[derive(sqlx::FromRow)]
struct NftWithMetadataRow {
    id: Uuid,
    contract_type: String,
    creator_address: String,
    genre: Option<String>,
    genres: Vec<String>,
}

pub(crate) async fn lookup_nft_with_metadata(
    elixir_pool: &PgPool,
    contract_address: &str,
    token_id_str: &str,
) -> crate::error::Result<Option<(Uuid, super::NftMetadata)>> {
    use crate::error::Error;
    // Ticket 037: validated canonical decimal uint256; anything else matches no row.
    let token_id = match TokenId::parse(token_id_str) {
        Ok(id) => id,
        Err(_) => return Ok(None),
    };
    // BUG-TAGS-01: this used to select a `tags` column that has never existed
    // on `nfts` (only `genre`/`genres` do — confirmed against the live schema)
    // — every call errored, silently swallowed by callers into an empty-tags
    // fallback. `genre`/`genres` are the real, populated columns.
    let result = sqlx::query_as::<_, NftWithMetadataRow>(
        "SELECT id, contract_type::text, creator_address, genre, \
         COALESCE(genres, ARRAY[]::text[]) AS genres \
         FROM nfts WHERE contract_address = $1 AND token_id = $2::numeric LIMIT 1",
    )
    .bind(contract_address.to_lowercase())
    .bind(&token_id)
    .fetch_optional(elixir_pool)
    .await
    .map_err(|e| Error::Database {
        message: "lookup_nft_with_metadata failed".into(),
        source: Some(e),
    })?;

    Ok(result.map(|r| {
        let tags = genre_slugs(r.genre.as_deref(), &r.genres);
        let meta = super::NftMetadata {
            contract_type: r.contract_type,
            creator_address: r.creator_address,
            tags,
        };
        (r.id, meta)
    }))
}

/// Fetch creator, contract_type, and tags for an NFT UUID.
/// Single entry point — for any caller with only a &PgPool.
#[derive(sqlx::FromRow)]
struct NftMetadataQueryRow {
    contract_type: String,
    creator_address: String,
    genre: Option<String>,
    genres: Vec<String>,
}

pub(crate) async fn nft_metadata(
    elixir_pool: &PgPool,
    nft_id: &Uuid,
) -> crate::error::Result<Option<super::NftMetadata>> {
    use crate::error::Error;
    // BUG-TAGS-01: see lookup_nft_with_metadata above — `tags` never existed
    // on `nfts`; this query errored on every call, and the caller's fallback
    // silently supplied empty tags for every interaction. Read the real
    // `genre`/`genres` columns instead.
    let result = sqlx::query_as::<_, NftMetadataQueryRow>(
        "SELECT contract_type::text, creator_address, genre, \
         COALESCE(genres, ARRAY[]::text[]) AS genres \
         FROM nfts WHERE id = $1",
    )
    .bind(nft_id)
    .fetch_optional(elixir_pool)
    .await
    .map_err(|e| Error::Database {
        message: "lookup_nft_metadata failed".into(),
        source: Some(e),
    })?;

    Ok(result.map(|r| super::NftMetadata {
        contract_type: r.contract_type,
        tags: genre_slugs(r.genre.as_deref(), &r.genres),
        creator_address: r.creator_address,
    }))
}

/// Counts from one `backfill_historical_nft_tags` pass.
pub(crate) struct BackfillStats {
    pub(crate) nfts_considered: u64,
    pub(crate) nfts_with_genres: u64,
    pub(crate) rows_updated: u64,
}

/// Chunk size for `backfill_historical_nft_tags`'s batched read/write —
/// mirrors `event_processor::reconciliation::RECONCILE_PAGE_SIZE`'s reasoning:
/// bounds memory/query size per round trip regardless of how many NFTs need
/// backfilling, at a small, safe cost of extra passes for very large runs.
const BACKFILL_CHUNK_SIZE: usize = 5_000;

#[derive(sqlx::FromRow)]
struct BackfillNftRow {
    id: Uuid,
    genre: Option<String>,
    genres: Vec<String>,
}

/// One-time backfill: for `user_interactions` rows whose `nft_tags` is
/// empty — the historical damage from BUG-TAGS-01 (the `nfts.tags` column
/// that never existed, fixed above in `nft_metadata`/`lookup_nft_with_metadata`) — look up each referenced NFT's *current*
/// genre/genres and fill `nft_tags` in with the same normalized slugs the
/// live path now produces. Best-effort: an NFT's genres may have changed
/// since the interaction happened, but this recovers real signal instead of
/// leaving it permanently empty.
///
/// Batched, not N+1: processes `BACKFILL_CHUNK_SIZE` NFTs per round trip —
/// one `WHERE id = ANY($1)` read and one JSONB-driven bulk `UPDATE` per
/// chunk, rather than one query per NFT.
///
/// Exposed at `POST /admin/backfill-nft-tags` (internal-key gated —
/// `api::profile::backfill_nft_tags`). Run
/// `recommendation::preferences::rebuild_all_user_preferences` afterward so
/// `tag_preferences`/`creator_preferences` get regenerated from the
/// newly-populated history.
pub(crate) async fn backfill_historical_nft_tags(
    indexer_db: &IndexerDb,
) -> Result<BackfillStats> {
    let empty_nft_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT nft_id FROM user_interactions WHERE cardinality(nft_tags) = 0",
    )
    .fetch_all(indexer_db.pool())
    .await
    .map_err(|e| Error::Database {
        message: "backfill_historical_nft_tags: failed to list empty-tag nft_ids".into(),
        source: Some(e),
    })?;

    let mut stats = BackfillStats {
        nfts_considered: empty_nft_ids.len() as u64,
        nfts_with_genres: 0,
        rows_updated: 0,
    };

    for chunk in empty_nft_ids.chunks(BACKFILL_CHUNK_SIZE) {
        // One batched read for the whole chunk instead of one query per NFT.
        let nft_rows: Vec<BackfillNftRow> = sqlx::query_as(
            "SELECT id, genre, COALESCE(genres, ARRAY[]::text[]) AS genres \
             FROM nfts WHERE id = ANY($1)",
        )
        .bind(chunk)
        .fetch_all(indexer_db.pool())
        .await
        .map_err(|e| Error::Database {
            message: "backfill_historical_nft_tags: batched genre lookup failed".into(),
            source: Some(e),
        })?;

        // Build one JSON payload {id, tags}[] for every NFT in the chunk
        // that actually has genre data — NFTs with no genres, or that no
        // longer exist (burned), are simply absent from nft_rows/this list
        // and left untouched.
        let mut payload: Vec<serde_json::Value> = Vec::with_capacity(nft_rows.len());
        for row in nft_rows {
            let slugs = genre_slugs(row.genre.as_deref(), &row.genres);
            if slugs.is_empty() {
                continue;
            }
            stats.nfts_with_genres += 1;
            payload.push(serde_json::json!({ "id": row.id.to_string(), "tags": slugs }));
        }

        if payload.is_empty() {
            continue;
        }

        // One batched UPDATE for the whole chunk instead of one per NFT.
        let result = sqlx::query(
            "UPDATE user_interactions ui \
             SET nft_tags = ARRAY(SELECT jsonb_array_elements_text(elem->'tags')) \
             FROM jsonb_array_elements($1::jsonb) AS elem \
             WHERE ui.nft_id = (elem->>'id')::uuid \
               AND cardinality(ui.nft_tags) = 0",
        )
        .bind(serde_json::Value::Array(payload))
        .execute(indexer_db.pool())
        .await
        .map_err(|e| Error::Database {
            message: "backfill_historical_nft_tags: batched update failed".into(),
            source: Some(e),
        })?;
        stats.rows_updated += result.rows_affected();
    }

    info!(
        nfts_considered = stats.nfts_considered,
        nfts_with_genres = stats.nfts_with_genres,
        rows_updated = stats.rows_updated,
        "backfill_historical_nft_tags: pass complete"
    );

    Ok(stats)
}

#[cfg(test)]
mod backfill_live {
    //! One-time, hand-run recovery script — not part of the normal test
    //! suite's signal. `cargo test` never runs this (ignored by default);
    //! run it explicitly and once with:
    //!   cargo test --lib event_processor::elixir_db::backfill_live -- --ignored --nocapture
    //! (also reachable at runtime via POST /admin/backfill-nft-tags —
    //! this test is a CLI-only alternative that doesn't need the server up)
    use super::*;

    #[tokio::test]
    #[ignore = "one-time historical data recovery — run manually against a real DB, not part of CI"]
    async fn run_backfill_historical_nft_tags() {
        let url = std::env::var("ELIXIR_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .expect("ELIXIR_DATABASE_URL or DATABASE_URL must be set");
        let indexer_db = IndexerDb::from_pool(PgPool::connect(&url).await.expect("connect"));

        let stats = backfill_historical_nft_tags(&indexer_db)
            .await
            .expect("backfill_historical_nft_tags failed");

        println!(
            "backfill complete: {} NFTs considered, {} had genres, {} user_interactions rows updated",
            stats.nfts_considered, stats.nfts_with_genres, stats.rows_updated
        );
    }

    /// The run above only proves the batched query *runs* — on this dev DB
    /// there's nothing to backfill, so it never actually exercises the
    /// batched JSONB UPDATE against a real empty-tag row. This test seeds
    /// one, under a throwaway NFT + interaction, and confirms the row is
    /// actually filled in correctly before cleaning up.
    #[tokio::test]
    #[ignore = "hits a real database — run manually, not part of CI"]
    async fn backfill_actually_fills_a_real_empty_tag_row() {
        const TEST_CONTRACT: &str = "0xbackfilllivetest0000000000000000000001";
        let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
        let pool = PgPool::connect(&database_url).await.expect("connect pool");

        // Throwaway NFT with real genre data — nfts.id/token_id/etc. carry
        // several NOT NULL columns with no defaults, so this is the minimal
        // valid row.
        let token_id = TokenId::from(Uuid::new_v4().as_u128() & 0x7FFF_FFFF_FFFF_FFFF);
        let (nft_id,): (Uuid,) = sqlx::query_as(
            "INSERT INTO nfts \
             (id, token_id, contract_address, contract_type, creator_address, owner_address, \
              created_at_block, inserted_at, updated_at, genre, genres) \
             VALUES (gen_random_uuid(), $1::numeric, $2, 'art', '0xcreatorbackfilltest', '0xcreatorbackfilltest', \
                     0, NOW(), NOW(), 'Minimalism', ARRAY['minimalism']) \
             RETURNING id",
        )
        .bind(&token_id)
        .bind(TEST_CONTRACT)
        .fetch_one(&pool)
        .await
        .expect("seed nft failed");

        // An interaction referencing it, with the empty nft_tags BUG-TAGS-01
        // left behind.
        sqlx::query(
            "INSERT INTO user_interactions \
             (id, event_id, user_address, nft_id, interaction_type, nft_contract_type, \
              nft_creator_address, nft_tags, created_at) \
             VALUES (gen_random_uuid(), $1, '0xbackfilllivetestuser000000000000000001', \
                     $2, 'like', 'art', '0xcreatorbackfilltest', '{}', NOW())",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(nft_id)
        .execute(&pool)
        .await
        .expect("seed interaction failed");

        let stats = backfill_historical_nft_tags(&IndexerDb::from_pool(pool.clone()))
            .await
            .expect("backfill_historical_nft_tags failed");

        assert!(stats.nfts_considered >= 1);
        assert!(stats.nfts_with_genres >= 1);
        assert!(stats.rows_updated >= 1);

        let (nft_tags,): (Vec<String>,) =
            sqlx::query_as("SELECT nft_tags FROM user_interactions WHERE nft_id = $1")
                .bind(nft_id)
                .fetch_one(&pool)
                .await
                .expect("expected the seeded row to still exist");
        assert_eq!(nft_tags, vec!["minimalism".to_string()]);

        // Cleanup.
        sqlx::query("DELETE FROM user_interactions WHERE nft_id = $1")
            .bind(nft_id)
            .execute(&pool)
            .await
            .expect("cleanup user_interactions failed");
        sqlx::query("DELETE FROM nfts WHERE contract_address = $1")
            .bind(TEST_CONTRACT)
            .execute(&pool)
            .await
            .expect("cleanup test nft failed");
    }
}

#[cfg(test)]
mod token_id_live {
    //! Hand-run proof (ticket 037) that every id query works against a REAL
    //! `numeric(78,0)` column with ids past u64: `token_id::text` reads,
    //! `$n::numeric` binds, and the `% 997` tie-break that replaced
    //! `CAST(token_id AS BIGINT) % 997` (which overflows on a big id).
    //!
    //! Safe by construction: everything runs on ONE connection against TEMP
    //! tables named `nfts` and `nft_features`. A temp table shadows any real table
    //! of the same name for that session and vanishes with it, so nothing
    //! persistent is read or written even if DATABASE_URL points at a database
    //! that has the real tables. Point it at a scratch database anyway:
    //!   DATABASE_URL=postgresql://<user>@localhost/<scratch_db> \
    //!     cargo test --bin theragraph token_id_live -- --ignored --nocapture
    //! (the URL needs a user: without one sqlx connects as "anonymous".)
    use super::*;
    use crate::recommendation::candidate_repository::{
        get_nfts_from_creators, list_affinity_candidates, list_candidates,
    };
    use crate::recommendation::features::{fill_features, get_features_batch};
    use sqlx::postgres::PgPoolOptions;

    const CONTRACT: &str = "0x037037037037037037037037037037037037037a";
    const ID_2_POW_70: &str = "1180591620717411303424";
    const ID_COPY_7_3: &str = "129127208515966861315";
    const ID_UINT256_MAX: &str =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935";

    async fn one_connection_pool() -> PgPool {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set (a scratch database)");
        PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect")
    }

    async fn create_temp_tables(pool: &PgPool) {
        sqlx::query(
            "CREATE TEMP TABLE nfts ( \
               id uuid PRIMARY KEY, token_id numeric(78,0), contract_address text NOT NULL, \
               contract_type text NOT NULL DEFAULT 'art', creator_address text NOT NULL DEFAULT '0xcreator', \
               genre text, genres text[], is_deleted boolean NOT NULL DEFAULT false, \
               is_original boolean NOT NULL DEFAULT true, is_blocked boolean NOT NULL DEFAULT false, \
               creation_time timestamp, inserted_at timestamp NOT NULL DEFAULT NOW(), \
               updated_at timestamp NOT NULL DEFAULT NOW(), ai_weight double precision NOT NULL DEFAULT 1.0)",
        )
        .execute(pool)
        .await
        .expect("temp nfts");
        sqlx::query(
            "CREATE TEMP TABLE nft_features ( \
               id uuid PRIMARY KEY DEFAULT gen_random_uuid(), nft_id uuid NOT NULL UNIQUE, \
               contract_address text NOT NULL, token_id numeric(78,0) NOT NULL, \
               tags text[] NOT NULL DEFAULT '{}', primary_color text, style text, mood text, genre text, \
               engagement_score real NOT NULL DEFAULT 0, trending_score real NOT NULL DEFAULT 0, \
               quality_score real NOT NULL DEFAULT 0.5, \
               inserted_at timestamp NOT NULL DEFAULT NOW(), updated_at timestamp NOT NULL DEFAULT NOW())",
        )
        .execute(pool)
        .await
        .expect("temp nft_features");
    }

    async fn insert_nft(pool: &PgPool, token_id: Option<&str>) -> Uuid {
        let (id,): (Uuid,) = sqlx::query_as(
            "INSERT INTO nfts (id, token_id, contract_address, genre, genres) \
             VALUES (gen_random_uuid(), $1::numeric, $2, 'Minimalism', ARRAY['minimalism']) RETURNING id",
        )
        .bind(token_id)
        .bind(CONTRACT)
        .fetch_one(pool)
        .await
        .expect("insert nft");
        id
    }

    #[tokio::test]
    #[ignore = "needs a Postgres (DATABASE_URL, a scratch database); uses TEMP tables only"]
    async fn ids_past_u64_round_trip_through_every_id_query() {
        let pool = one_connection_pool().await;
        create_temp_tables(&pool).await;

        // ── lookups by (contract, token id) on a numeric(78,0) column ────────
        let mut uuids = Vec::new();
        for id in [ID_2_POW_70, ID_COPY_7_3, ID_UINT256_MAX] {
            let uuid = insert_nft(&pool, Some(id)).await;
            uuids.push(uuid);
            let found = lookup_nft_with_metadata(&pool, CONTRACT, id)
                .await
                .expect("lookup")
                .unwrap_or_else(|| panic!("lookup_nft_with_metadata must find {id}"));
            assert_eq!(found.0, uuid);
            assert_eq!(found.1.tags, vec!["minimalism".to_string()]);
        }
        // A neighbouring id (what a double or an i64 would collapse onto) is a different token.
        assert!(lookup_nft_with_metadata(&pool, CONTRACT, "1180591620717411303425")
            .await
            .unwrap()
            .is_none());
        // Refused spellings never reach SQL and never match.
        for bad in ["", "007", "-1", "1e3", " 5", "1.0", "115792089237316195423570985008687907853269984665640564039457584007913129639936"] {
            assert!(lookup_nft_with_metadata(&pool, CONTRACT, bad).await.unwrap().is_none(), "{bad:?}");
        }
        // A draft (lazy-mint listing with no on-chain token yet): token_id NULL.
        let draft_uuid = insert_nft(&pool, None).await;

        // ── feature store: write with ::numeric, read with token_id::text ────
        assert_eq!(fill_features(&pool, None).await.expect("fill_features"), 4);
        assert_eq!(fill_features(&pool, None).await.expect("fill_features again"), 0, "nothing left to write");
        let rows = get_features_batch(&pool, &uuids).await.expect("get_features_batch");
        assert_eq!(rows.len(), 3);
        for (uuid, id) in uuids.iter().zip([ID_2_POW_70, ID_COPY_7_3, ID_UINT256_MAX]) {
            let row = rows.iter().find(|r| r.nft_id == uuid.to_string()).expect("row");
            assert_eq!(row.token_id.as_str(), id);
        }

        // ── candidate queries: token_id::text, and the `% 997` tie-break ─────
        let candidates = list_candidates(&pool, None, 50, 0).await.expect("list_candidates");
        assert_eq!(candidates.len(), 4, "3 minted + 1 draft");
        let mut ids: Vec<Option<&str>> = candidates.iter().map(|c| c.token_id.as_ref().map(TokenId::as_str)).collect();
        ids.sort();
        let mut expected = vec![Some(ID_COPY_7_3), Some(ID_2_POW_70), Some(ID_UINT256_MAX), None];
        expected.sort();
        assert_eq!(ids, expected);

        let affinity = list_affinity_candidates(&pool, &["minimalism".to_string()], &[], None, 50)
            .await
            .expect("list_affinity_candidates");
        assert_eq!(affinity.len(), 4, "3 minted + 1 draft");

        let by_creator = get_nfts_from_creators(&pool, &["0xcreator".to_string()], None, 50, 0)
            .await
            .expect("get_nfts_from_creators");
        assert_eq!(by_creator.len(), 4);
        assert!(by_creator.iter().any(|c| c.id.as_deref() == Some(draft_uuid.to_string().as_str()) && c.token_id.is_none()));
        let big: Vec<&str> = by_creator.iter().filter_map(|c| c.token_id.as_ref()).map(TokenId::as_str).collect();
        assert!(big.contains(&ID_UINT256_MAX) && big.contains(&ID_2_POW_70) && big.contains(&ID_COPY_7_3));
    }
}
