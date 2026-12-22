//! Configuration management for TheraGraph Engine
//!
//! Provides strongly-typed configuration with validation, environment variable parsing,
//! and sensible defaults. Supports both development and production environments.
//!
//! # Reading the environment
//!
//! Every environment read of the service goes through this module, so a spelling means one thing and
//! a typo is never silent. `parse_flag` and `parse_number` are the two parsers (pure: they take the raw
//! `Option<&str>`, so tests inject any value); `env_flag` / `env_number` / `env_text` read the process
//! environment through them.
//!
//! **Numbers**: unset or empty is the default. A value that is set and does not parse refuses to boot
//! (`Error::InvalidConfig`), naming the variable and never its value.
//!
//! **Flags**: written at different times, they accept different spellings, and deployed environments
//! depend on them, so each keeps exactly the truthiness it had. None was widened:
//!
//! | rule            | flags                                                    | on                                | off                         |
//! |-----------------|----------------------------------------------------------|-----------------------------------|-----------------------------|
//! | `OnUnlessFalse` | `PURCHASE_SIGNALS_ENABLED`, `NEBULA_POOL`                | unset, empty, every other value   | exactly `false`             |
//! | `OffUnlessTrue` | `NEBULA_SKIP_VERSION_CHECK`                              | exactly `true`                    | unset, empty, every other   |
//! | `TrueOrFalse`   | `KAFKA_ENABLED`, `KAFKA_IDEMPOTENT`, `API_CORS_ENABLED`  | exactly `true`                    | exactly `false`             |
//!
//! Surprises worth knowing: with `OnUnlessFalse`, `False`, `FALSE`, `0`, `off` and `no` all stay ON;
//! with `OffUnlessTrue`, `True`, `TRUE`, `1` and `yes` all stay OFF; with `TrueOrFalse`, any other
//! spelling (`False`, `0`, empty) silently means the flag's default, which is ON for all three.
//!
//! # Example
//! ```no_run
//! use theragraph::Config;
//! let config = Config::from_env().expect("failed to load config");
//! println!("RPC URL: {}", config.blockchain.rpc_url);
//! ```

use crate::error::{Error, Result};
use std::time::Duration;
use tracing::{info, warn};

/// Main application configuration
#[derive(Debug, Clone)]
pub struct Config {
    /// Blockchain/RPC configuration
    pub blockchain: BlockchainConfig,
    /// Kafka configuration
    pub kafka: KafkaConfig,
    /// Database configuration
    pub database: DatabaseConfig,
    /// Elixir database configuration (for NFT count updates)
    pub elixir_database: DatabaseConfig,
    /// API server configuration
    pub api: ApiConfig,
    /// Contract addresses
    pub contracts: ContractAddresses,
    /// Recommendation engine configuration
    pub recommendation: RecommendationConfig,
    /// Nebula graph connection and its operational switches
    pub nebula: NebulaConfig,
    /// The purchase-signal follower
    pub purchase_signals: PurchaseSignalsConfig,
    /// Connections of the indexer's own small Postgres pool (`INDEXER_POOL_SIZE`), so the hourly
    /// recommendation update bursts cannot starve cursor writes.
    pub indexer_pool_size: u32,
}

/// Nebula graph configuration: where it is, which transport talks to it, and the switches around it.
#[derive(Clone)]
pub struct NebulaConfig {
    pub host: String,
    pub port: String,
    pub user: String,
    /// Never printed: `Debug` masks it.
    pub password: String,
    /// Sessions of the persistent pool transport (`NEBULA_POOL_SIZE`).
    pub pool_size: usize,
    /// The persistent pool transport (the default); `NEBULA_POOL=false` selects the subprocess one (dev).
    pub use_pool: bool,
    /// An operator's acknowledgement that a schema-version mismatch may be ignored at boot.
    pub skip_version_check: bool,
    /// Max dead-letter inserts per minute while Nebula is down (`NEBULA_DLQ_RATE_LIMIT_PER_MIN`).
    pub dlq_rate_limit_per_min: u64,
}

impl std::fmt::Debug for NebulaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NebulaConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"****")
            .field("pool_size", &self.pool_size)
            .field("use_pool", &self.use_pool)
            .field("skip_version_check", &self.skip_version_check)
            .field("dlq_rate_limit_per_min", &self.dlq_rate_limit_per_min)
            .finish()
    }
}

impl NebulaConfig {
    /// The dev credentials a Nebula started with its defaults accepts. There is no notion of a
    /// production profile in this service yet, so they are kept (with a boot warning, see
    /// `uses_default_credentials`); a profile would refuse them.
    const DEV_USER: &'static str = "root";
    const DEV_PASSWORD: &'static str = "nebula";

    pub fn from_env() -> Result<Self> {
        Self::from_lookup(&|key| std::env::var(key).ok())
    }

    /// `from_env` over any source of variables (tests inject a map).
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self> {
        Ok(Self {
            host: get("NEBULA_HOST").unwrap_or_else(|| "graphd".to_owned()),
            port: get("NEBULA_PORT").unwrap_or_else(|| "9669".to_owned()),
            user: get("NEBULA_USER").unwrap_or_else(|| Self::DEV_USER.to_owned()),
            password: get("NEBULA_PASSWORD").unwrap_or_else(|| Self::DEV_PASSWORD.to_owned()),
            pool_size: parse_number("NEBULA_POOL_SIZE", get("NEBULA_POOL_SIZE").as_deref(), 8)?,
            use_pool: parse_flag(Flag::OnUnlessFalse, get("NEBULA_POOL").as_deref()),
            skip_version_check: parse_flag(Flag::OffUnlessTrue, get("NEBULA_SKIP_VERSION_CHECK").as_deref()),
            dlq_rate_limit_per_min: parse_number("NEBULA_DLQ_RATE_LIMIT_PER_MIN", get("NEBULA_DLQ_RATE_LIMIT_PER_MIN").as_deref(), 100)?,
        })
    }

    /// True when the connection uses the dev defaults (no `NEBULA_USER` / `NEBULA_PASSWORD` given).
    pub fn uses_default_credentials(&self) -> bool {
        self.user == Self::DEV_USER && self.password == Self::DEV_PASSWORD
    }
}

/// The purchase-signal follower: tails Elixir `purchases` and records each sale as a Purchase signal.
#[derive(Debug, Clone)]
pub struct PurchaseSignalsConfig {
    /// `PURCHASE_SIGNALS_ENABLED`: on unless exactly `false`.
    pub enabled: bool,
    /// `PURCHASE_SIGNALS_POLL_SECS` (default 30, at least 1).
    pub poll_secs: u64,
    /// `PURCHASE_SIGNALS_BACKFILL_HOURS`: how far back the first run starts (default 48).
    pub backfill_hours: u64,
}

impl PurchaseSignalsConfig {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            enabled: env_flag("PURCHASE_SIGNALS_ENABLED", Flag::OnUnlessFalse),
            poll_secs: env_number("PURCHASE_SIGNALS_POLL_SECS", 30u64)?.max(1),
            backfill_hours: env_number("PURCHASE_SIGNALS_BACKFILL_HOURS", 48u64)?,
        })
    }
}

/// Where the inline (Kafka-less) handlers notify Elixir, and the key they present.
#[derive(Clone)]
pub struct ElixirNotifyConfig {
    /// `ELIXIR_NOTIFY_URL`, else `{ELIXIR_API_URL}/internal/notify`; `None` when neither is set.
    pub notify_url: Option<String>,
    /// `INTERNAL_API_KEY` (empty when unset). Never printed.
    pub api_key: String,
}

impl ElixirNotifyConfig {
    pub fn from_env() -> Self {
        let notify_url = env_text("ELIXIR_NOTIFY_URL").or_else(|| {
            // Derive from ELIXIR_API_URL if present: http://host:4000 → http://host:4000/internal/notify
            env_text("ELIXIR_API_URL").map(|base| format!("{}/internal/notify", base.trim_end_matches('/')))
        });
        Self { notify_url, api_key: env_text("INTERNAL_API_KEY").unwrap_or_default() }
    }
}

/// Blockchain RPC configuration
#[derive(Debug, Clone)]
pub struct BlockchainConfig {
    /// RPC endpoint URL
    pub rpc_url: String,
    /// Chain ID (e.g., 100 for Gnosis)
    pub chain_id: u64,
    /// Block to start indexing from
    pub start_block: u64,
    /// Polling interval for new blocks
    pub poll_interval: Duration,
    /// Maximum blocks to process per batch
    pub batch_size: u64,
    /// Maximum retries for RPC calls
    pub max_retries: u32,
    /// Base delay for exponential backoff
    pub retry_delay: Duration,
    /// Delay between RPC requests to avoid rate limiting (milliseconds)
    pub request_delay_ms: u64,
    /// Delay after rate limit error (seconds)
    pub rate_limit_backoff_secs: u64,
}

/// Kafka configuration
#[derive(Debug, Clone)]
pub struct KafkaConfig {
    /// Kafka broker addresses (comma-separated)
    pub brokers: String,
    /// Consumer group ID
    pub group_id: String,
    /// Topics to produce to
    pub topics: KafkaTopics,
    /// Producer configuration
    pub producer: KafkaProducerConfig,
    /// Whether Kafka is enabled
    pub enabled: bool,
}

/// Kafka topic names
#[derive(Debug, Clone)]
pub struct KafkaTopics {
    pub blockchain_events: String,
    pub user_actions: String,
    pub recommendations: String,
    /// Low-latency topic for events that trigger user notifications.
    /// Consumed by PriorityKafkaConsumer (batch_size=1, timeout=0ms) so
    /// UserFollowed / ContentLiked events aren't queued behind ContentMinted
    /// analytics bursts. Set KAFKA_TOPIC_NOTIFICATIONS_PRIORITY to enable.
    pub notifications_priority: String,
}

/// Kafka producer configuration
#[derive(Debug, Clone)]
pub struct KafkaProducerConfig {
    /// Message timeout
    pub message_timeout: Duration,
    /// Delivery timeout (how long a single produce call waits for delivery)
    pub delivery_timeout: Duration,
    /// Maximum message size in bytes
    pub max_message_bytes: usize,
    /// Batch size for producer
    pub batch_size: usize,
    /// Linger time before sending batch
    pub linger: Duration,
    /// Compression type (none, gzip, snappy, lz4, zstd)
    pub compression: String,
    /// Acknowledgment level (0, 1, all)
    pub acks: String,
    /// Enable idempotent producer
    pub idempotent: bool,
    /// Reconnect backoff in ms
    pub reconnect_backoff_ms: u64,
    /// Reconnect backoff max in ms
    pub reconnect_backoff_max_ms: u64,
    /// Retries (if not using infinite retries)
    pub retries: u32,
    /// Optional librdkafka debug categories
    pub rdkafka_debug: Option<String>,
    /// Number of local send attempts before giving up
    pub send_max_attempts: u32,
    /// Base backoff in ms for send retries (exponential)
    pub send_backoff_base_ms: u64,
}

/// Database configuration
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    /// PostgreSQL connection URL
    pub url: String,
    /// Maximum connections in pool
    pub max_connections: u32,
    /// Minimum connections to keep open
    pub min_connections: u32,
    /// Connection timeout
    pub connect_timeout: Duration,
    /// Idle timeout for connections
    pub idle_timeout: Duration,
    /// Maximum lifetime for connections
    pub max_lifetime: Duration,
    /// Enable statement caching
    pub statement_cache_size: usize,
    /// `SET statement_timeout` on every new connection, in milliseconds (`DB_STATEMENT_TIMEOUT_MS`, default 8000, at most one hour).
    pub statement_timeout_ms: u32,
}

/// `DB_STATEMENT_TIMEOUT_MS`, read once for every pool. A malformed or implausible value refuses to boot here, not on each new connection.
fn statement_timeout_ms() -> Result<u32> {
    let ms = env_number("DB_STATEMENT_TIMEOUT_MS", 8_000u32)?;
    if ms > 3_600_000 {
        return Err(Error::InvalidConfig { key: "DB_STATEMENT_TIMEOUT_MS", message: "must be at most 3600000 (one hour)".into() });
    }
    Ok(ms)
}

/// API server configuration
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Port to listen on
    pub port: u16,
    /// Host to bind to
    pub host: String,
    /// Request timeout
    pub request_timeout: Duration,
    /// Maximum request body size
    pub max_body_size: usize,
    /// Enable CORS
    pub cors_enabled: bool,
    /// Allowed origins for CORS
    pub cors_origins: Vec<String>,
    /// Bearer token for /metrics endpoint (None = metrics disabled)
    pub metrics_secret: Option<String>,
    /// Pre-shared key for internal service calls
    pub internal_api_key: Option<String>,
}

/// Contract addresses
#[derive(Debug, Clone)]
pub struct ContractAddresses {
    pub thera_friendz: String,
    pub thera_social: String,
    /// v10 `TheraFriendzV2` — the contract therafriendz actually mints every
    /// content type against today (see `therafriendz/tokens.ts`). Separate
    /// from `thera_friendz` (v1/legacy) because its event ABI is completely
    /// different (`ListingCreated`/`CopyPurchased`/… vs `ContentMinted`/…) —
    /// see `indexer::thera_friendz_v2`.
    pub thera_friendz_v2: String,
}

// ============================================================================
// TheraFriendz Contract Constants
// ============================================================================

/// TheraFriendz contract address on Sepolia testnet
///
/// Redeployed 2026-09-21: redeemVoucher's signature check used raw
/// ECDSA.recover(hash, sig) == voucher.creator, which can never succeed for
/// a smart-account creator (no private key) — now uses
/// SignatureChecker.isValidSignatureNow, paired with a matching fix in
/// TheraAccount.sol's isValidSignature. See therawallet/contracts/TheraFriendz.sol.
pub const THERA_FRIENDZ: &str = "0x11d0e8f0ed3e7bbbf2fd4ca33ad9cd9aa798b0e8";

// The v3 market (`TheraFriendzV3`, same event ABI as `TheraFriendzV2`) is not a constant any more: it mints copy ids `(originalId << 64) | serial`
// (ticket 037, `crate::token_id`) and a redeploy replaces it, so its address comes from the chain manifest (`chain_manifest::marketplace`, the same
// file the app, the indexer and the bundler read). `THERA_FRIENDZ_V2_ADDRESS` in the environment still wins; a stale override beats the manifest,
// so do not leave one set after a redeploy. A fresh cursor starts at `START_BLOCK`; set `START_BLOCK` to the manifest's
// `marketStartBlock` to begin at the deployment instead of replaying older blocks.

/// Starting block for TheraFriendz contract indexing (sepolia — 2026-09-21 redeploy)
pub const START_BLOCK: u64 = 11748133;
// Event signature hex strings are NOT kept here — they live as inline literals
// in events.rs (the authoritative consumer) to avoid an unused-constant that
// the compiler can't verify is wired up correctly.

/// Recommendation engine configuration
#[derive(Debug, Clone)]
pub struct RecommendationConfig {
    /// Cache TTL for recommendations
    pub cache_ttl: Duration,
    /// Maximum candidates to consider
    pub max_candidates: usize,
    /// Minimum score threshold
    pub min_score: f32,
    /// Diversity factor (0.0-1.0)
    pub diversity_factor: f32,
    /// How often to update trending scores
    pub trending_update_interval: Duration,
    /// How often to update engagement scores
    pub engagement_update_interval: Duration,
    /// Preference decay rate
    pub preference_decay_rate: f32,
    /// Redis URL for recommendation cache layer (optional, graceful degradation)
    pub redis_url: Option<String>,
    /// Scoring semaphore capacity — how many concurrent rayon scoring calls are allowed.
    /// None (default) → 2 × rayon::current_num_threads(), min 4.
    /// Set REC_SCORING_CONCURRENCY to override at runtime (useful when collocating
    /// the engine with other CPU-bound services on the same host).
    pub scoring_concurrency: Option<usize>,
}

impl Config {
    /// Load configuration from environment variables
    pub fn from_env() -> Result<Self> {
        // Prefer loading env from a directory of files (FFOLDER) for platforms that mount secrets as files.
        // Each file name is the env var name and its contents is the value.
        if let Ok(folder) = std::env::var("FFOLDER") {
            let p = std::path::Path::new(&folder);
            if p.is_dir() {
                match std::fs::read_dir(p) {
                    Ok(entries) => {
                        for entry in entries {
                            if let Ok(e) = entry {
                                if let Ok(fname) = e.file_name().into_string() {
                                    let fpath = e.path();
                                    if fpath.is_file() {
                                        if let Ok(mut contents) = std::fs::read_to_string(&fpath) {
                                            // Trim trailing newlines/spaces
                                            contents = contents.trim().to_string();
                                            // Only set env var if not already set in the environment
                                            if std::env::var(&fname).is_err() {
                                                std::env::set_var(&fname, contents);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        log::warn!("Failed to read FFOLDER {}: {}", folder, err);
                    }
                }
                log::info!("Loaded configuration from FFOLDER={}", folder);
            }
        } else {
            // Try to load .env file (ignore if not found)
            dotenvy::dotenv().ok();
        }

        let blockchain = BlockchainConfig::from_env()?;
        let chain_id = blockchain.chain_id;
        let config = Self {
            blockchain,
            kafka: KafkaConfig::from_env()?,
            database: DatabaseConfig::from_env()?,
            elixir_database: DatabaseConfig::from_env_elixir()?,
            api: ApiConfig::from_env()?,
            contracts: ContractAddresses::from_env(chain_id)?,
            recommendation: RecommendationConfig::from_env()?,
            nebula: NebulaConfig::from_env()?,
            purchase_signals: PurchaseSignalsConfig::from_env()?,
            indexer_pool_size: env_number("INDEXER_POOL_SIZE", 5u32)?,
        };

        config.validate()?;
        config.log_summary();

        Ok(config)
    }

    /// Validate configuration
    fn validate(&self) -> Result<()> {
        // Validate blockchain config
        if self.blockchain.rpc_url.is_empty() {
            return Err(Error::InvalidConfig {
                key: "RPC_URL",
                message: "RPC URL cannot be empty".into(),
            });
        }

        // Validate only the active contract addresses (social + friends)
        for (name, addr) in [
            ("THERA_FRIEND_ADDRESS", &self.contracts.thera_friendz),
            ("THERA_SOCIAL_ADDRESS", &self.contracts.thera_social),
            ("THERA_FRIENDZ_V2_ADDRESS", &self.contracts.thera_friendz_v2),
        ] {
            if !addr.starts_with("0x") || addr.len() != 42 {
                return Err(Error::InvalidConfig {
                    key: name,
                    message: format!("Invalid Ethereum address: {}", addr).into(),
                });
            }
        }

        // Validate pool size
        if self.database.max_connections < self.database.min_connections {
            return Err(Error::InvalidConfig {
                key: "DB_MAX_CONNECTIONS",
                message: "max_connections must be >= min_connections".into(),
            });
        }

        Ok(())
    }

    /// Log configuration summary (without sensitive data)
    fn log_summary(&self) {
        info!("Configuration loaded:");
        info!("  Blockchain:");
        info!("    RPC URL: {}", mask_url(&self.blockchain.rpc_url));
        info!("    Chain ID: {}", self.blockchain.chain_id);
        info!("    Start Block: {}", self.blockchain.start_block);
        info!("    Poll Interval: {:?}", self.blockchain.poll_interval);
        info!("  Contracts:");
        info!("    TheraFriendz (v1):  {}", self.contracts.thera_friendz);
        info!("    TheraFriendzV2 (v10): {}", self.contracts.thera_friendz_v2);
        info!("  Database:");
        info!(
            "    Pool Size: {}-{}",
            self.database.min_connections, self.database.max_connections
        );
        info!("  API:");
        info!("    Listening on: {}:{}", self.api.host, self.api.port);
        info!("  Recommendation:");
        info!(
            "    scoring_concurrency: {}",
            self.recommendation.scoring_concurrency
                .map(|n| n.to_string())
                .unwrap_or_else(|| "auto (2×rayon threads)".to_string())
        );
        info!("  Nebula:");
        info!("    Host: {}:{} (pool={}, pool_size={})", self.nebula.host, self.nebula.port, self.nebula.use_pool, self.nebula.pool_size);
        if self.nebula.uses_default_credentials() {
            warn!("    NEBULA_USER / NEBULA_PASSWORD are the dev defaults (root / nebula)");
        }
        info!("  Kafka:");
        info!("    Enabled: {}", self.kafka.enabled);
        if self.kafka.enabled {
            info!("    Brokers: {}", self.kafka.brokers);
        }
    }
}

impl BlockchainConfig {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            rpc_url: get_env("RPC_URL")?,
            chain_id: get_env_parsed("CHAIN_ID")?,
            start_block: env_number("START_BLOCK", START_BLOCK)?,
            poll_interval: Duration::from_millis(
                env_number("POLL_INTERVAL_MS", 2000)?,
            ),
            batch_size: env_number("BLOCK_BATCH_SIZE", 100)?,
            max_retries: env_number("RPC_MAX_RETRIES", 5)?,
            retry_delay: Duration::from_millis(
                env_number("RPC_RETRY_DELAY_MS", 2000)?,
            ),
            request_delay_ms: env_number("RPC_REQUEST_DELAY_MS", 200)?,
            rate_limit_backoff_secs: env_number("RPC_RATE_LIMIT_BACKOFF_SECS", 30)?,
        })
    }
}

impl KafkaConfig {
    pub fn from_env() -> Result<Self> {
        let enabled = env_flag("KAFKA_ENABLED", Flag::TrueOrFalse { default: true });

        Ok(Self {
            brokers: get_env_or("KAFKA_BROKERS", "kafka:29092"),
            group_id: get_env_or("KAFKA_GROUP_ID", "theragraph-engine"),
            enabled,
            topics: KafkaTopics {
                blockchain_events: get_env_or("KAFKA_TOPIC_BLOCKCHAIN", "blockchain.events"),
                user_actions: get_env_or("KAFKA_TOPIC_USER_ACTIONS", "user.actions"),
                recommendations: get_env_or("KAFKA_TOPIC_RECOMMENDATIONS", "recommendations"),
                notifications_priority: get_env_or("KAFKA_TOPIC_NOTIFICATIONS_PRIORITY", "notifications.priority"),
            },
            producer: KafkaProducerConfig {
                message_timeout: Duration::from_millis(
                    env_number("KAFKA_MESSAGE_TIMEOUT_MS", 5000)?,
                ),
                delivery_timeout: Duration::from_millis(
                    env_number("KAFKA_DELIVERY_TIMEOUT_MS", 120000)?,
                ),
                max_message_bytes: env_number("KAFKA_MAX_MESSAGE_BYTES", 20 * 1024 * 1024)?,
                batch_size: env_number("KAFKA_BATCH_SIZE", 16384)?,
                linger: Duration::from_millis(
                    env_number("KAFKA_LINGER_MS", 5)?,
                ),
                compression: get_env_or("KAFKA_COMPRESSION", "lz4"),
                acks: get_env_or("KAFKA_ACKS", "all"),
                idempotent: env_flag("KAFKA_IDEMPOTENT", Flag::TrueOrFalse { default: true }),
                reconnect_backoff_ms: env_number("KAFKA_RECONNECT_BACKOFF_MS", 1000)?,
                reconnect_backoff_max_ms: env_number("KAFKA_RECONNECT_BACKOFF_MAX_MS", 10000)?,
                retries: env_number("KAFKA_CLIENT_RETRIES", 2147483647u32)?,
                rdkafka_debug: {
                    let s = get_env_or("KAFKA_RDKAFKA_DEBUG", "");
                    if s.is_empty() { None } else { Some(s) }
                },
                send_max_attempts: env_number("KAFKA_SEND_MAX_ATTEMPTS", 5)?,
                send_backoff_base_ms: env_number("KAFKA_SEND_BACKOFF_BASE_MS", 200)?,
            },
        })
    }
}

impl DatabaseConfig {
    pub fn from_env() -> Result<Self> {
        let url = get_env("DATABASE_URL").unwrap_or_else(|_| {
            let user = std::env::var("USER").unwrap_or_else(|_| "postgres".to_string());
            format!("postgres://{}@localhost/theragraph_dev", user)
        });

        Ok(Self {
            url,
            max_connections: env_number("DB_MAX_CONNECTIONS", 15)?,
            min_connections: env_number("DB_MIN_CONNECTIONS", 5)?,
            connect_timeout: Duration::from_secs(
                env_number("DB_CONNECT_TIMEOUT_SECS", 30)?,
            ),
            idle_timeout: Duration::from_secs(
                env_number("DB_IDLE_TIMEOUT_SECS", 600)?,
            ),
            max_lifetime: Duration::from_secs(
                env_number("DB_MAX_LIFETIME_SECS", 3600)?,
            ),
            statement_cache_size: env_number("DB_STATEMENT_CACHE_SIZE", 100)?,
            statement_timeout_ms: statement_timeout_ms()?,
        })
    }

    pub fn from_env_elixir() -> Result<Self> {
        let url = get_env("ELIXIR_DATABASE_URL")
            .or_else(|_| get_env("DATABASE_URL"))
            .unwrap_or_else(|_| {
                let user = std::env::var("USER").unwrap_or_else(|_| "postgres".to_string());
                format!("postgres://{}@localhost/theragraph_dev", user)
            });

        Ok(Self {
            url,
            max_connections: env_number("ELIXIR_DB_MAX_CONNECTIONS", 10)?,
            min_connections: env_number("ELIXIR_DB_MIN_CONNECTIONS", 2)?,
            connect_timeout: Duration::from_secs(
                env_number("ELIXIR_DB_CONNECT_TIMEOUT_SECS", 30)?,
            ),
            idle_timeout: Duration::from_secs(
                env_number("ELIXIR_DB_IDLE_TIMEOUT_SECS", 600)?,
            ),
            max_lifetime: Duration::from_secs(
                env_number("ELIXIR_DB_MAX_LIFETIME_SECS", 3600)?,
            ),
            statement_cache_size: env_number("ELIXIR_DB_STATEMENT_CACHE_SIZE", 50)?,
            statement_timeout_ms: statement_timeout_ms()?,
        })
    }
}

impl ApiConfig {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            port: env_number("API_PORT", 8080)?,
            host: get_env_or("API_HOST", "0.0.0.0"),
            request_timeout: Duration::from_secs(
                env_number("API_REQUEST_TIMEOUT_SECS", 30)?,
            ),
            max_body_size: env_number("API_MAX_BODY_SIZE", 10 * 1024 * 1024)?,
            cors_enabled: env_flag("API_CORS_ENABLED", Flag::TrueOrFalse { default: true }),
            // BUG-002: default to empty (deny all cross-origin) instead of "*".
            // In production, set API_CORS_ORIGINS to the specific TheraApp domain(s).
            cors_origins: get_env_or("API_CORS_ORIGINS", "")
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            metrics_secret:    std::env::var("METRICS_SECRET").ok().filter(|s| !s.is_empty()),
            internal_api_key:  std::env::var("INTERNAL_API_KEY").ok().filter(|s| !s.is_empty()),
        })
    }
}

impl ContractAddresses {
    pub fn from_env(chain_id: u64) -> Result<Self> {
        // Accept multiple environment variable names for compatibility
        let friends_addr = std::env::var("THERA_FRIEND_ADDRESS")
            .or_else(|_| std::env::var("THERA_FRIENDZ_ADDRESS"))
            .or_else(|_| std::env::var("FRIENDZ_ADDRESS"))
            .unwrap_or_else(|_| THERA_FRIENDZ.to_string());

        // THERA_SOCIAL_ADDRESS is deprecated; fall back to friends address if unset
        let social_addr =
            std::env::var("THERA_SOCIAL_ADDRESS").unwrap_or_else(|_| friends_addr.clone());

        // The marketplace: the environment wins, otherwise the chain manifest's address for this chain. A chain whose manifest names
        // none refuses to start (a market address of ANOTHER chain is worse than none).
        let friendz_v2_addr = match std::env::var("THERA_FRIENDZ_V2_ADDRESS") {
            Ok(address) => address,
            Err(_) => chain_manifest::marketplace(chain_id).ok_or_else(|| Error::InvalidConfig {
                key: "THERA_FRIENDZ_V2_ADDRESS",
                message: format!("the chain manifest names no marketplace for CHAIN_ID={chain_id}: set THERA_FRIENDZ_V2_ADDRESS").into(),
            })?,
        };

        Ok(Self {
            thera_friendz: friends_addr,
            thera_social: social_addr,
            thera_friendz_v2: friendz_v2_addr,
        })
    }
}

impl RecommendationConfig {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            cache_ttl: Duration::from_secs(
                env_number("REC_CACHE_TTL_SECS", 300)?,
            ),
            max_candidates: env_number("REC_MAX_CANDIDATES", 1000)?,
            min_score: env_number("REC_MIN_SCORE", 0.1)?,
            diversity_factor: env_number("REC_DIVERSITY_FACTOR", 0.2)?,
            trending_update_interval: Duration::from_secs(
                env_number("REC_TRENDING_UPDATE_SECS", 3600)?,
            ),
            engagement_update_interval: Duration::from_secs(
                env_number("REC_ENGAGEMENT_UPDATE_SECS", 3600)?,
            ),
            preference_decay_rate: env_number("REC_PREFERENCE_DECAY", 0.95)?,
            redis_url: std::env::var("REDIS_URL").ok(),
            scoring_concurrency: Some(env_number::<usize>("REC_SCORING_CONCURRENCY", 0)?).filter(|&n| n > 0),
        })
    }
}

// ============================================================================
// Helper functions
// ============================================================================

/// Get required environment variable
fn get_env(key: &'static str) -> Result<String> {
    std::env::var(key).map_err(|_| Error::MissingEnvVar { var: key })
}

/// Get environment variable with default
fn get_env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// Get and parse a required environment variable. A bad value names the variable, never the value.
fn get_env_parsed<T: std::str::FromStr>(key: &'static str) -> Result<T> {
    let value = get_env(key)?;
    value.parse().map_err(|_| not_a_number(key))
}

/// How a boolean environment flag is read. Each rule is the truthiness one family of flags always had
/// (see the table in the module docs); a rule is never widened, because deployed environments depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    /// On unless the value is exactly `false`: unset, empty, `False`, `0`, `off` all stay on.
    OnUnlessFalse,
    /// Off unless the value is exactly `true`: unset, empty, `True`, `1`, `yes` all stay off.
    OffUnlessTrue,
    /// Exactly `true` or `false`; any other spelling (including empty and unset) is `default`.
    TrueOrFalse { default: bool },
}

/// The one flag parser: `raw` is the variable's value, `None` when it is unset.
pub fn parse_flag(rule: Flag, raw: Option<&str>) -> bool {
    match rule {
        Flag::OnUnlessFalse => raw != Some("false"),
        Flag::OffUnlessTrue => raw == Some("true"),
        Flag::TrueOrFalse { default } => raw.and_then(|v| v.parse().ok()).unwrap_or(default),
    }
}

/// The one number parser: unset or empty is `default`; a value that does not parse is an error naming
/// `key` and never the value.
pub fn parse_number<T: std::str::FromStr>(key: &'static str, raw: Option<&str>, default: T) -> Result<T> {
    match raw {
        None | Some("") => Ok(default),
        Some(v) => v.parse().map_err(|_| not_a_number(key)),
    }
}

fn not_a_number(key: &'static str) -> Error {
    Error::InvalidConfig { key, message: "is not a valid number".into() }
}

/// A flag read from the process environment (`parse_flag` over the variable; non-unicode counts as unset).
pub fn env_flag(key: &str, rule: Flag) -> bool {
    parse_flag(rule, std::env::var(key).ok().as_deref())
}

/// A number read from the process environment (`parse_number` over the variable).
pub fn env_number<T: std::str::FromStr>(key: &'static str, default: T) -> Result<T> {
    parse_number(key, std::env::var(key).ok().as_deref(), default)
}

/// A text variable: `Some` when set (even empty), `None` when unset.
pub fn env_text(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Mask sensitive parts of URL
fn mask_url(url: &str) -> String {
    // Mask password if present
    if let Some(at_pos) = url.find('@') {
        if let Some(colon_pos) = url[..at_pos].rfind(':') {
            let (before, after) = url.split_at(colon_pos + 1);
            let (_, rest) = after.split_at(at_pos - colon_pos - 1);
            return format!("{}****{}", before, rest);
        }
    }
    url.to_string()
}

// ============================================================================
// Tests
// ============================================================================


mod chain_manifest;

#[cfg(test)]
mod tests;

