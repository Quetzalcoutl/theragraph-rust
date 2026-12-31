use super::*;

fn config(url: &str) -> DatabaseConfig {
    DatabaseConfig {
        url: url.into(),
        max_connections: 2,
        min_connections: 1,
        connect_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(60),
        max_lifetime: Duration::from_secs(300),
        statement_cache_size: 10,
        statement_timeout_ms: 8_000,
    }
}

#[test]
fn two_urls_for_one_database_are_seen_as_one() {
    let same = |a: &str, b: &str| same_database(&config(a), &config(b));
    assert!(same("postgres://one@db/thera", "postgresql://two@DB:5432/thera?sslmode=disable"));
    assert!(!same("postgres://one@db/thera", "postgres://one@db/ranker"));
    assert!(!same("postgres://one@db/thera", "postgres://one@other/thera"));
}

/// An empty database of its own, beside the one in DATABASE_URL. Dropped by `gone`.
struct Empty {
    server: PgPool,
    name: String,
    config: DatabaseConfig,
}

impl Empty {
    async fn new() -> Option<Self> {
        let url = std::env::var("DATABASE_URL").ok()?;
        let server = PgPool::connect(&url).await.expect("connect");
        let name = format!("ranker_start_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}"))).execute(&server).await.expect("create database");
        let own = PgConnectOptions::from_str(&url).unwrap().database(&name).to_url_lossy().to_string();
        Some(Self { server, name, config: config(&own) })
    }

    async fn gone(self) {
        sqlx::query(AssertSqlSafe(format!("DROP DATABASE {} WITH (FORCE)", self.name))).execute(&self.server).await.expect("drop database");
    }
}

async fn has(pool: &PgPool, table: &str) -> bool {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL").bind(table).fetch_one(pool).await.expect("look up table")
}

/// What the indexer's first migrations do that matters here: tables made WITHOUT "if not exists".
async fn indexer_migrates(pool: &PgPool) {
    for sql in [
        "CREATE TABLE schema_migrations (version bigint PRIMARY KEY)",
        "CREATE TABLE nfts (id uuid PRIMARY KEY)",
        "CREATE TABLE indexer_state (id uuid PRIMARY KEY, contract_address text NOT NULL, contract_type text NOT NULL, \
           last_block bigint NOT NULL, inserted_at timestamp NOT NULL, updated_at timestamp NOT NULL)",
        "CREATE UNIQUE INDEX ON indexer_state (contract_address, contract_type)",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap_or_else(|e| panic!("the indexer could not run its migrations: {e}"));
    }
}

#[tokio::test]
async fn either_service_may_start_first_on_an_empty_indexer_database() {
    for ranker_first in [true, false] {
        let Some(empty) = Empty::new().await else { return };
        let db = IndexerDb::connect(&empty.config).await.expect("connect");
        if ranker_first {
            db.migrate().await.expect("ranker's tables");
            for theirs in ["indexer_state", "user_preferences", "user_interactions", "recommendation_cache"] {
                assert!(!has(&db, theirs).await, "{theirs} is the indexer's to create");
            }
        }
        indexer_migrates(&db).await;
        db.migrate().await.expect("ranker's tables, also on a later start");
        assert!(has(&db, "nft_features").await && has(&db, "nebula_write_failures").await);
        db.close().await;
        empty.gone().await;
    }
}

/// Production's indexer database ran the ranker's whole list before 2026-12-30. That record stays and stops nothing.
#[tokio::test]
async fn a_database_that_ran_the_whole_list_still_starts() {
    let Some(empty) = Empty::new().await else { return };
    let db = IndexerDb::connect(&empty.config).await.expect("connect");
    sqlx::migrate!("./migrations").run(db.pool()).await.expect("the old way");
    let old = "SELECT count(*) FROM _sqlx_migrations";
    let before: i64 = sqlx::query_scalar(old).fetch_one(db.pool()).await.unwrap();
    sqlx::query("INSERT INTO nft_features (nft_id, contract_address, token_id) VALUES (gen_random_uuid(), '0xkept', 1)")
        .execute(db.pool())
        .await
        .expect("a row to keep");

    db.migrate().await.expect("first start of the new version");
    db.migrate().await.expect("second start");

    assert_eq!(sqlx::query_scalar::<_, i64>(old).fetch_one(db.pool()).await.unwrap(), before);
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM nft_features").fetch_one(db.pool()).await.unwrap(), 1);
    db.close().await;
    empty.gone().await;
}

/// One database for both, as on a laptop: the ranker waits for the indexer instead of taking its table names.
#[tokio::test]
async fn on_a_shared_database_the_ranker_lets_the_indexer_go_first() {
    let Some(empty) = Empty::new().await else { return };
    let ranker = RankerDb::connect(&empty.config).await.expect("connect");
    let err = ranker.migrate(true).await.expect_err("the indexer has not run yet");
    assert!(err.to_string().contains("indexer"), "{err}");
    assert!(!has(&ranker, "indexer_state").await);

    // On a database of its own there is nobody to wait for.
    ranker.migrate(false).await.expect("the ranker's own database");
    assert!(has(&ranker, "indexer_state").await && has(&ranker, "purchase_signal_cursor").await);
    ranker.close().await;
    empty.gone().await;
}
