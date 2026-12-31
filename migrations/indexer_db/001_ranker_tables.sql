-- The ranker's own tables that live in the INDEXER's database, beside the works they describe.
-- Run by `database::IndexerDb::migrate`, recorded in `_sqlx_migrations_ranker`.
--
-- Every statement is safe where the tables are already there: until 2026-12-30 the ranker ran its whole list
-- (`migrations/*.sql`) on this database, and one database may still play both parts on a laptop.
-- Tables the indexer owns (`indexer_state`, `user_preferences`, `user_interactions`, `recommendation_cache`) are never
-- named here: their columns come from the indexer's own migrations, whichever service starts first.

CREATE TABLE IF NOT EXISTS nft_features (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    nft_id UUID NOT NULL UNIQUE,
    contract_address VARCHAR(42) NOT NULL,
    token_id NUMERIC(78,0) NOT NULL,
    tags TEXT[] NOT NULL DEFAULT '{}',
    primary_color VARCHAR(20),
    style VARCHAR(50),
    mood VARCHAR(50),
    genre VARCHAR(50),
    engagement_score REAL NOT NULL DEFAULT 0.0,
    trending_score REAL NOT NULL DEFAULT 0.0,
    quality_score REAL NOT NULL DEFAULT 0.5,
    embedding_vector REAL[],
    inserted_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- A database that stopped before the ranker's migration 018 still holds a bigint.
DO $$
BEGIN
    IF (SELECT data_type FROM information_schema.columns
        WHERE table_schema = current_schema() AND table_name = 'nft_features' AND column_name = 'token_id') <> 'numeric' THEN
        ALTER TABLE nft_features ALTER COLUMN token_id TYPE NUMERIC(78,0) USING token_id::numeric;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS idx_nft_features_tags ON nft_features USING GIN(tags);

CREATE TABLE IF NOT EXISTS nebula_write_failures (
    id              BIGSERIAL PRIMARY KEY,
    operation_type  TEXT        NOT NULL,
    user_address    TEXT,
    post_id         TEXT,
    query_preview   TEXT        NOT NULL,
    error_message   TEXT        NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    replayed_at     TIMESTAMPTZ,
    replay_count    INT         NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS nebula_write_failures_created_at_idx
    ON nebula_write_failures (created_at DESC);

CREATE INDEX IF NOT EXISTS nebula_write_failures_operation_type_idx
    ON nebula_write_failures (operation_type, created_at DESC);

CREATE INDEX IF NOT EXISTS nebula_write_failures_replay_queue_idx
    ON nebula_write_failures (created_at ASC)
    WHERE replayed_at IS NULL AND replay_count < 10;
