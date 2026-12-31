//! The handlers through the real router (`build_router`): the status and the body each route answers with.
//!
//! The state is real except for what a test must not need: a Postgres pool that is lazy and unreachable (any handler that touches the database fails with a pool timeout after
//! 200 ms), no Redis, no graph, and a stub feed where a test wants a canned feed. The tests are the contract of the HTTP surface: they pin what a caller sees, so a change of
//! how handlers fail shows up here as a changed line.

use super::*;
use sqlx::PgPool;
use crate::recommendation::scoring::{RecommendationReason, ScoredNft};
use axum::body::Body;
use tower::ServiceExt;

const KEY: &str = "test-key";
const ADDR: &str = "0xab5801a7d398351b8be11c439e05c5b3259aec9b";
const NFT_ID: &str = "6f9619ff-8b86-d011-b42d-00c04fc964ff";

/// A feed that answers with a canned result.
struct StubFeed(Result<usize, &'static str>);

#[async_trait::async_trait]
impl FeedSource for StubFeed {
    fn name(&self) -> &'static str {
        "stub"
    }
    async fn candidates(&self, _user: &str, _limit: usize, _ct: Option<&str>) -> anyhow::Result<Vec<ScoredNft>> {
        match self.0 {
            Ok(n) => Ok((0..n)
                .map(|i| ScoredNft {
                    nft_id: format!("nft-{i}").into(),
                    token_id: crate::token_id::TokenId::from(1u64),
                    contract_address: "0xdeadbeef".into(),
                    score: 0.9,
                    reason: RecommendationReason::Discovery,
                    contract_type: "ERC721".into(),
                    creator_address: "0xcafe".into(),
                    tags: vec![].into(),
                })
                .collect()),
            Err(why) => Err(anyhow::anyhow!(why)),
        }
    }
}

fn dead_pool() -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .expect("a lazy pool builds without connecting")
}

fn app_with_trending(trending: Arc<dyn FeedSource>) -> Router {
    app_on(dead_pool(), trending, None, None)
}

fn app_on(
    pool: PgPool,
    trending: Arc<dyn FeedSource>,
    graph: Option<Arc<dyn GraphTraversal>>,
    task_tracker: Option<Arc<tokio_util::task::TaskTracker>>,
) -> Router {
    let engine = RecommendationEngine::new(crate::database::IndexerDb::from_pool(pool.clone()));
    let metrics_handle = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder().handle();
    let stub: Arc<dyn FeedSource> = Arc::new(StubFeed(Ok(0)));
    let state = Arc::new(AppState {
        board_cache: Arc::new(BoardCacheState::with_cache(pool.clone(), None)),
        pool: crate::database::IndexerDb::from_pool(pool),
        engine,
        metrics_handle,
        metrics_secret: None,
        internal_api_key: Some(KEY.to_owned()),
        graph,
        task_tracker,
        following_feed: Arc::clone(&stub),
        enhanced_feed: Arc::clone(&stub),
        personalized_feed: stub,
        trending_feed: trending,
        ready: Arc::new(AtomicBool::new(true)),
    });
    build_router(state, CorsLayer::new())
}

fn app() -> Router {
    app_with_trending(Arc::new(StubFeed(Ok(2))))
}

/// One request with the internal key; the status and the raw body text.
async fn call(app: &Router, method: &str, uri: &str, json: Option<serde_json::Value>) -> (StatusCode, String) {
    call_with(app, method, uri, json, Some(KEY)).await
}

async fn call_with(app: &Router, method: &str, uri: &str, json: Option<serde_json::Value>, key: Option<&str>) -> (StatusCode, String) {
    let mut req = axum::http::Request::builder().method(method).uri(uri);
    if let Some(k) = key {
        req = req.header("x-api-key", k);
    }
    let body = match json {
        Some(v) => {
            req = req.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The Error type's answer to an infrastructure failure: this status, its code, the generic message, never the internal detail.
fn assert_infrastructure_failure(status: StatusCode, body: &str, what: &str) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {body}");
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("{what}: not the Error type's JSON: {body:?}"));
    assert_eq!(v["error"]["code"], "DATABASE_ERROR", "{what}");
    assert_eq!(v["error"]["message"], "Service temporarily unavailable", "{what}");
    assert!(!body.contains("127.0.0.1"), "{what} leaked the host: {body}");
}

/// A refusal made by the handler itself: this status and no body.
async fn refused(app: &Router, method: &str, uri: &str, json: Option<serde_json::Value>, want: StatusCode) {
    let (status, body) = call(app, method, uri, json.clone()).await;
    assert_eq!((status, body.as_str()), (want, ""), "{method} {uri} {json:?}");
}

fn interaction(kind: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut v = serde_json::json!({ "user_address": ADDR, "nft_id": NFT_ID, "interaction_type": kind });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    v
}

// ── feeds ──────────────────────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn trending_serves_the_feed_and_needs_no_key() {
    let (status, body) = call_with(&app(), "GET", "/api/v1/trending?limit=5", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!((v["total"].as_u64(), v["has_more"].as_bool()), (Some(2), Some(false)));
}

#[tokio::test]
async fn trending_refuses_an_unknown_contract_type_with_a_bare_400() {
    refused(&app(), "GET", "/api/v1/trending?contract_type=NOPE", None, StatusCode::BAD_REQUEST).await;
}

#[tokio::test]
async fn trending_whose_feed_fails_answers_500() {
    let app = app_with_trending(Arc::new(StubFeed(Err("db down: secret-host:5432"))));
    let (status, body) = call_with(&app, "GET", "/api/v1/trending", None, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.contains("secret-host"), "a failing feed never leaks its message: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).expect("a failure answers with the Error type's JSON body");
    assert_eq!((v["error"]["code"].as_str(), v["error"]["message"].as_str()), (Some("INTERNAL_ERROR"), Some("An internal error occurred")));
}

#[tokio::test]
async fn the_per_user_feeds_refuse_a_bad_address_and_serve_through_the_fallback() {
    let app = app();
    for uri in ["/api/v1/feed/nope", "/api/v1/enhanced-feed/nope", "/api/v1/recommendations/nope"] {
        refused(&app, "GET", uri, None, StatusCode::BAD_REQUEST).await;
    }
    for uri in ["/api/v1/enhanced-feed/{a}?contract_type=NOPE", "/api/v1/recommendations/{a}?contract_type=NOPE"] {
        refused(&app, "GET", &uri.replace("{a}", ADDR), None, StatusCode::BAD_REQUEST).await;
    }
    for uri in ["/api/v1/feed/{a}", "/api/v1/enhanced-feed/{a}"] {
        let (status, _) = call(&app, "GET", &uri.replace("{a}", ADDR), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: a failing primary falls back, a feed never answers 5xx");
    }
}

#[tokio::test]
async fn recommendations_reject_too_many_genre_slugs_and_answer_503_without_the_database() {
    let app = app();
    let too_many = (0..=MAX_GENRE_SLUGS).map(|i| format!("g{i}")).collect::<Vec<_>>().join(",");
    refused(&app, "GET", &format!("/api/v1/recommendations/{ADDR}?genre_slugs={too_many}"), None, StatusCode::BAD_REQUEST).await;
    let (status, body) = call(&app, "GET", &format!("/api/v1/recommendations/{ADDR}"), None).await;
    assert_infrastructure_failure(status, &body, "recommendations");
}

// ── interactions ───────────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn interactions_refuse_what_validate_interaction_refuses() {
    let app = app();
    let none = serde_json::json!({});
    for (label, body) in [
        ("bad user", interaction("like", serde_json::json!({ "user_address": "nope" }))),
        ("bad creator", interaction("like", serde_json::json!({ "nft_creator_address": "nope" }))),
        ("bad uuid", interaction("like", serde_json::json!({ "nft_id": "not-a-uuid" }))),
        ("bad type", interaction("teleport", none.clone())),
        ("negative duration", interaction("view", serde_json::json!({ "view_duration_ms": -1 }))),
        ("duration over an hour", interaction("view", serde_json::json!({ "view_duration_ms": 3_600_001 }))),
        ("listen under 30 s", interaction("listen", serde_json::json!({ "view_duration_ms": 29_999 }))),
        ("listen pct above 1", interaction("listen", serde_json::json!({ "view_duration_ms": 60_000, "pct_played": 1.5 }))),
    ] {
        let (status, text) = call(&app, "POST", "/api/v1/interactions", Some(body)).await;
        assert_eq!((status, text.as_str()), (StatusCode::BAD_REQUEST, ""), "{label}");
    }
}

#[tokio::test]
async fn a_valid_interaction_whose_database_write_fails_is_a_503() {
    let (status, body) = call(&app(), "POST", "/api/v1/interactions", Some(interaction("like", serde_json::json!({})))).await;
    assert_infrastructure_failure(status, &body, "interactions");
}

// Live (runs only with DATABASE_URL): a play inside the window is still a success, and writes nothing to the graph.
#[tokio::test]
async fn a_looped_listen_reaches_the_graph_once() {
    use crate::recommendation::graph_client::{test_support::CannedTransport, GraphClient};
    let Ok(url) = std::env::var("DATABASE_URL") else { return };
    let pool = PgPool::connect(&url).await.expect("connect");
    let user = format!("0x{}00000000", uuid::Uuid::new_v4().simple());
    let work = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO nfts (id, contract_address, contract_type, creator_address, owner_address, inserted_at, updated_at) \
         VALUES ($1, '0xloopedlistentestloopedlistentest00000', 'music', $2, $2, NOW(), NOW())",
    )
    .bind(work)
    .bind(ADDR)
    .execute(&pool)
    .await
    .expect("insert work");

    let (transport, log) = CannedTransport::new("");
    let graph: Arc<dyn GraphTraversal> = Arc::new(GraphClient::with_transport(transport));
    let tracker = Arc::new(tokio_util::task::TaskTracker::new());
    let app = app_on(pool.clone(), Arc::new(StubFeed(Ok(0))), Some(graph), Some(Arc::clone(&tracker)));
    let listen = serde_json::json!({ "user_address": user, "nft_id": work.to_string(), "interaction_type": "listen", "view_duration_ms": 40_000 });
    for _ in 0..2 {
        let (status, _) = call(&app, "POST", "/api/v1/interactions", Some(listen.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    tracker.close();
    tracker.wait().await;

    let edges = log.lock().unwrap().iter().filter(|q| q.contains(&format!("ml:{user}:{work}"))).count();
    assert_eq!(edges, 1);

    for sql in ["DELETE FROM user_interactions WHERE user_address = $1", "DELETE FROM user_preferences WHERE user_address = $1"] {
        sqlx::query(sql).bind(&user).execute(&pool).await.ok();
    }
    sqlx::query("DELETE FROM nfts WHERE id = $1").bind(work).execute(&pool).await.ok();
}

// ── preferences, seeding, rebuilds ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn preference_routes_refuse_a_bad_address_with_a_bare_400() {
    let app = app();
    refused(&app, "GET", "/api/v1/preferences/nope", None, StatusCode::BAD_REQUEST).await;
    refused(&app, "POST", "/admin/rebuild-preferences/nope", None, StatusCode::BAD_REQUEST).await;
    let seed = serde_json::json!({ "eureka": {}, "profile": {} });
    refused(&app, "POST", "/api/v1/users/nope/genesis_seed", Some(seed), StatusCode::BAD_REQUEST).await;
    let tags = serde_json::json!({ "user_address": "nope", "tag_preferences": {} });
    refused(&app, "POST", "/api/v1/preferences/tags", Some(tags), StatusCode::BAD_REQUEST).await;
}

#[tokio::test]
async fn onboarding_seed_refuses_bad_presets_with_a_bare_400() {
    let app = app();
    for presets in [serde_json::json!([]), serde_json::json!(["not_a_preset"]), serde_json::json!(vec!["collector"; 11])] {
        let body = serde_json::json!({ "user_address": ADDR, "presets": presets });
        refused(&app, "POST", "/api/v1/preferences/seed", Some(body), StatusCode::BAD_REQUEST).await;
    }
    let bad_user = serde_json::json!({ "user_address": "nope", "presets": ["collector"] });
    refused(&app, "POST", "/api/v1/preferences/seed", Some(bad_user), StatusCode::BAD_REQUEST).await;
}

/// Every route whose work is a database call, against a database that cannot be reached.
#[tokio::test]
async fn routes_that_need_the_database_answer_503_when_the_pool_is_exhausted() {
    let app = app();
    let seed = serde_json::json!({ "user_address": ADDR, "presets": ["collector"] });
    let genesis = serde_json::json!({ "eureka": {}, "profile": {} });
    let tags = serde_json::json!({ "user_address": ADDR, "tag_preferences": { "house": 0.5 } });
    for (method, uri, body) in [
        ("GET", format!("/api/v1/preferences/{ADDR}"), None),
        ("POST", "/api/v1/preferences/seed".to_owned(), Some(seed)),
        ("POST", format!("/api/v1/users/{ADDR}/genesis_seed"), Some(genesis)),
        ("POST", "/api/v1/preferences/tags".to_owned(), Some(tags)),
        ("POST", format!("/admin/rebuild-preferences/{ADDR}"), None),
        ("POST", "/admin/rebuild-preferences".to_owned(), None),
        ("POST", "/admin/backfill-nft-tags".to_owned(), None),
    ] {
        let (status, text) = call(&app, method, &uri, body).await;
        assert_infrastructure_failure(status, &text, &format!("{method} {uri}"));
    }
}

// ── companion signal, genre preferences, suggestions, erasure ──────────────────────────────────────────────────────

fn signal(extra: serde_json::Value) -> serde_json::Value {
    let mut v = serde_json::json!({ "user_address": ADDR, "companion_id": "mara", "signal_type": "music_preference", "confidence": 0.7 });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    v
}

#[tokio::test]
async fn companion_signal_validates_then_accepts_without_a_graph() {
    let app = app();
    for (label, body) in [
        ("bad user", signal(serde_json::json!({ "user_address": "nope" }))),
        ("bad type", signal(serde_json::json!({ "signal_type": "mood" }))),
        ("empty companion", signal(serde_json::json!({ "companion_id": "" }))),
        ("confidence", signal(serde_json::json!({ "confidence": 1.5 }))),
        ("style tag", signal(serde_json::json!({ "style_tags": ["no spaces"] }))),
        ("genre ids", signal(serde_json::json!({ "genre_ids": [1, 2, 3, 4] }))),
        ("time context", signal(serde_json::json!({ "time_context": "a\"b" }))),
        ("affinity", signal(serde_json::json!({ "artist_affinity": ["nope"] }))),
    ] {
        let (status, text) = call(&app, "POST", "/api/v1/companion-signal", Some(body)).await;
        assert_eq!((status, text.as_str()), (StatusCode::BAD_REQUEST, ""), "{label}");
    }
    let (status, text) = call(&app, "POST", "/api/v1/companion-signal", Some(signal(serde_json::json!({})))).await;
    assert_eq!((status, text.as_str()), (StatusCode::CREATED, ""));
}

#[tokio::test]
async fn genre_preferences_validate_and_answer_without_a_graph() {
    let app = app();
    refused(&app, "POST", "/api/v1/genre-preferences/nope", Some(serde_json::json!({ "genre_slugs": [] })), StatusCode::BAD_REQUEST).await;
    let too_many: Vec<String> = (0..=MAX_GENRE_SLUGS).map(|i| format!("g{i}")).collect();
    refused(&app, "POST", &format!("/api/v1/genre-preferences/{ADDR}"), Some(serde_json::json!({ "genre_slugs": too_many })), StatusCode::BAD_REQUEST).await;
    let (status, text) = call(&app, "POST", &format!("/api/v1/genre-preferences/{ADDR}"), Some(serde_json::json!({ "genre_slugs": ["deep-house"] }))).await;
    assert_eq!((status, text.as_str()), (StatusCode::CREATED, ""));
    refused(&app, "GET", "/api/v1/genre-preferences/nope", None, StatusCode::BAD_REQUEST).await;
    let (status, text) = call(&app, "GET", &format!("/api/v1/genre-preferences/{ADDR}"), None).await;
    assert_eq!((status, text.as_str()), (StatusCode::OK, r#"{"genre_slugs":[]}"#));
}

#[tokio::test]
async fn suggestions_refuse_a_bad_address_and_answer_a_fallback_without_a_graph() {
    let app = app();
    refused(&app, "GET", &format!("/api/v1/users/suggestions/nope/{ADDR}"), None, StatusCode::BAD_REQUEST).await;
    refused(&app, "GET", &format!("/api/v1/users/suggestions/{ADDR}/nope"), None, StatusCode::BAD_REQUEST).await;
    let (status, text) = call(&app, "GET", &format!("/api/v1/users/suggestions/{ADDR}/{ADDR}"), None).await;
    assert_eq!((status, text.as_str()), (StatusCode::OK, r#"{"suggestions":[],"source":"fallback"}"#));
}

#[tokio::test]
async fn erasure_routes_refuse_a_bad_address_and_succeed_without_a_graph() {
    let app = app();
    refused(&app, "DELETE", "/api/v1/companion-signal?user_address=nope", None, StatusCode::BAD_REQUEST).await;
    refused(&app, "DELETE", "/api/v1/users/nope", None, StatusCode::BAD_REQUEST).await;
    let (status, text) = call(&app, "DELETE", &format!("/api/v1/companion-signal?user_address={ADDR}"), None).await;
    assert_eq!((status, text.as_str()), (StatusCode::OK, r#"{"deleted":0}"#));
    let (status, text) = call(&app, "DELETE", &format!("/api/v1/users/{ADDR}"), None).await;
    assert_eq!((status, text.as_str()), (StatusCode::NO_CONTENT, ""));
}

// ── admin and crypto ────────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn phase_shadow_wants_a_key_header_and_a_phase() {
    let app = app();
    let (status, text) = call_with(&app, "POST", "/admin/phase-shadow", Some(serde_json::json!({ "next_phase": 2 })), None).await;
    assert_eq!((status, text.as_str()), (StatusCode::UNAUTHORIZED, ""));
    refused(&app, "POST", "/admin/phase-shadow", Some(serde_json::json!({})), StatusCode::BAD_REQUEST).await;
    let (status, text) = call(&app, "POST", "/admin/phase-shadow", Some(serde_json::json!({ "next_phase": 2 }))).await;
    assert_eq!((status, text.as_str()), (StatusCode::ACCEPTED, ""));
}

#[tokio::test]
async fn verify_routes_refuse_oversized_and_malformed_input() {
    let app = app();
    let big = "A".repeat(200_000 / 4);
    let long = serde_json::json!({ "message": big, "signature": "AAAA", "public_key": "AAAA" });
    refused(&app, "POST", "/api/v1/crypto/dilithium/verify", Some(long), StatusCode::PAYLOAD_TOO_LARGE).await;
    let not_b64 = serde_json::json!({ "message": "!!!", "signature": "AAAA", "public_key": "AAAA" });
    refused(&app, "POST", "/api/v1/crypto/dilithium/verify", Some(not_b64), StatusCode::BAD_REQUEST).await;
    let long_eth = serde_json::json!({ "message": "x".repeat(MAX_ETH_MESSAGE_LEN + 1), "signature": "0x00" });
    refused(&app, "POST", "/api/v1/crypto/eth/verify", Some(long_eth), StatusCode::PAYLOAD_TOO_LARGE).await;
    let bad_sig = serde_json::json!({ "message": "hi", "signature": "0x00" });
    refused(&app, "POST", "/api/v1/crypto/eth/verify", Some(bad_sig), StatusCode::BAD_REQUEST).await;
}

#[tokio::test]
async fn a_key_route_without_the_key_is_a_bare_401_before_any_handler_runs() {
    let (status, text) = call_with(&app(), "GET", &format!("/api/v1/preferences/{ADDR}"), None, None).await;
    assert_eq!((status, text.as_str()), (StatusCode::UNAUTHORIZED, ""));
}
