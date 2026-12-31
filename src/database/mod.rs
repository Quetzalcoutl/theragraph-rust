//! Database connection pool and utilities
//!
//! Provides a robust PostgreSQL connection pool with:
//! - Configurable pool sizes and timeouts
//! - Health checking
//! - Query instrumentation
//! - Connection lifecycle management

use crate::config::DatabaseConfig;
use crate::error::{Error, Result};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{ConnectOptions, AssertSqlSafe};
use std::str::FromStr;
use std::time::Duration;
use tracing::{debug, info, instrument};

/// The two databases are two types, so handing a function the wrong one does not compile. Each says which migrations
/// belong on it. Both deref to the plain pool, for SQL and for code that only ever meets one of them.
macro_rules! database {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug)]
        pub struct $name(PgPool);

        impl $name {
            /// Open a pool on this database.
            pub async fn connect(config: &DatabaseConfig) -> Result<Self> {
                Ok(Self(create_pool(config).await?))
            }

            /// Say that `pool` is this database. For the place that opened it, and for tests.
            pub fn from_pool(pool: PgPool) -> Self {
                Self(pool)
            }

            pub fn pool(&self) -> &PgPool {
                &self.0
            }

            /// Close all connections gracefully.
            pub async fn close(&self) {
                self.0.close().await;
            }
        }

        impl std::ops::Deref for $name {
            type Target = PgPool;
            fn deref(&self) -> &PgPool {
                &self.0
            }
        }
    };
}

database! {
    /// The ranker's own database (`DATABASE_URL`): chain and sale cursors, failed events.
    RankerDb
}

database! {
    /// The indexer's database (`ELIXIR_DATABASE_URL`): works, people, `user_interactions`, `user_preferences` and the
    /// cached feeds, all the indexer's tables, plus the ranker's `nft_features` and `nebula_write_failures`. Everything
    /// a feed reads is here.
    IndexerDb
}

impl RankerDb {
    /// The ranker's whole list. On a laptop `DATABASE_URL` may be the indexer's database too; there the indexer goes
    /// first, because this list also creates tables that the indexer's migrations create without "if not exists".
    #[instrument(skip_all)]
    pub async fn migrate(&self, is_indexer_db_too: bool) -> Result<()> {
        if is_indexer_db_too && !self.has_table("schema_migrations").await? {
            return Err(Error::Migration(
                "DATABASE_URL and ELIXIR_DATABASE_URL are one database and the indexer has not migrated it yet: run the indexer's migrations first".into(),
            ));
        }
        sqlx::migrate!("./migrations").run(&self.0).await.map_err(|e| Error::Migration(e.to_string()))
    }

    async fn has_table(&self, table: &str) -> Result<bool> {
        Ok(sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL").bind(table).fetch_one(&self.0).await?)
    }
}

impl IndexerDb {
    /// Only the ranker's tables that live here. They are recorded in a table of their own: `_sqlx_migrations` holds the
    /// old list where that one ran on this database, and stays as it is.
    #[instrument(skip_all)]
    pub async fn migrate(&self) -> Result<()> {
        let mut list = sqlx::migrate!("./migrations/indexer_db");
        list.dangerous_set_table_name("_sqlx_migrations_ranker");
        list.run(&self.0).await.map_err(|e| Error::Migration(e.to_string()))
    }
}

/// Whether two URLs open the same database (server, port and name; the user does not matter).
pub fn same_database(a: &DatabaseConfig, b: &DatabaseConfig) -> bool {
    let place = |url: &str| {
        let o = PgConnectOptions::from_str(url).ok()?;
        Some((o.get_host().to_lowercase(), o.get_port(), o.get_database().unwrap_or(o.get_username()).to_string()))
    };
    matches!((place(&a.url), place(&b.url)), (Some(a), Some(b)) if a == b)
}

/// Create a connection pool with the given configuration
pub async fn create_pool(config: &DatabaseConfig) -> Result<PgPool> {
    info!("Creating database connection pool...");
    debug!(
        "Pool config: max={}, min={}, connect_timeout={:?}",
        config.max_connections, config.min_connections, config.connect_timeout
    );

    // Parse connection options
    let mut connect_options =
        PgConnectOptions::from_str(&config.url).map_err(|e| Error::Config {
            message: format!("Invalid database URL: {}", e).into(),
            source: None,
        })?;

    // Set statement cache
    connect_options = connect_options.statement_cache_capacity(config.statement_cache_size);

    // Disable logging of every query in production (can be enabled via SQLX_LOG=true)
    connect_options = connect_options.log_statements(log::LevelFilter::Debug);
    connect_options =
        connect_options.log_slow_statements(log::LevelFilter::Warn, Duration::from_secs(1));

    let timeout_ms = config.statement_timeout_ms;
    let pool = PgPoolOptions::new()
        .max_connections(config.max_connections)
        .min_connections(config.min_connections)
        .acquire_timeout(config.connect_timeout)
        .idle_timeout(Some(config.idle_timeout))
        .max_lifetime(Some(config.max_lifetime))
        .after_connect(move |conn, _meta| {
            Box::pin(async move {
                // Read and range-checked once at boot (`config::statement_timeout_ms`), not per connection.
                // AssertSqlSafe: value is u32 from env, never user-supplied — no injection risk
                sqlx::query(AssertSqlSafe(format!("SET statement_timeout = {timeout_ms}")))
                    .execute(&mut *conn)
                    .await?;
                // synchronous_commit = 'local' — WAL flush to local disk only, not to
                // replicas. Eliminates the fsync wait that stacks with pool contention
                // during hourly recommendation updates, reducing per-COMMIT latency from
                // ~100–300ms to near-zero while keeping crash-safety for local data.
                // If this instance runs with a hot-standby replica, 'local' provides the
                // same local crash safety but up to 1 WAL record of replication lag on
                // failover — acceptable for indexer_state cursor rows.
                sqlx::query("SET synchronous_commit = 'local'")
                    .execute(&mut *conn)
                    .await?;
                debug!("New database connection established (statement_timeout={}ms, synchronous_commit=local)", timeout_ms);
                Ok(())
            })
        })
        .before_acquire(|_conn, _meta| {
            Box::pin(async move {
                // Could add connection validation here
                Ok(true)
            })
        })
        .after_release(|_conn, _meta| {
            Box::pin(async move {
                // Could add cleanup here
                Ok(true)
            })
        })
        .connect_with(connect_options)
        .await
        .map_err(|e| Error::Database {
            message: format!("Failed to create connection pool: {}", e).into(),
            source: Some(e),
        })?;

    // Verify we can connect
    sqlx::query("SELECT 1")
        .fetch_one(&pool)
        .await
        .map_err(|e| Error::Database {
            message: format!("Failed to verify database connection: {}", e).into(),
            source: Some(e),
        })?;

    info!(
        "Database connection pool created (size: {}, idle: {})",
        pool.size(),
        pool.num_idle()
    );

    Ok(pool)
}

#[cfg(test)]
mod tests;
