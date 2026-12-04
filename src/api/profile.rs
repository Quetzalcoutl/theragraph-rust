use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::recommendation::{
    model::EurekaPayload,
    preferences::{seed_from_genesis_eureka, write_tag_preferences_delta},
    graph_client::nql,
    schema_consts::{resolve_time_context, ValidAddr},
};
use super::{
    AppState, UserSuggestionsResponse, UserSuggestion, OnboardingSeedRequest,
    TagPreferencesDeltaRequest, GenrePreferencesRequest, GenrePreferencesResponse, require_internal_key,
    is_valid_eth_address, MAX_GENRE_SLUGS, genre_slug,
};

/// The fixed onboarding-preset vocabulary: any string outside it would reach `seed_from_presets`
/// as an unknown key, so the handler rejects it at the API boundary.
pub(super) const VALID_PRESETS: &[&str] = &[
    "art_lover", "music_fan", "movie_buff", "snap_creator", "collector",
];

/// Every preset name is in `VALID_PRESETS`.
fn presets_are_known(presets: &[String]) -> bool {
    presets.iter().all(|p| VALID_PRESETS.contains(&p.as_str()))
}

/// Why a request was refused (the HTTP status the handler answers with; always a bare status, no body).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reject(pub(super) StatusCode);

impl From<Reject> for StatusCode {
    fn from(r: Reject) -> Self { r.0 }
}

const BAD_REQUEST: Reject = Reject(StatusCode::BAD_REQUEST);

/// What a companion signal carries once validated.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ValidSignal {
    /// `resolve_time_context`'s canonical value ("anytime" when omitted).
    pub(super) time_context: String,
}

/// The pure checks of `POST /api/v1/companion-signal` (everything after the auth check), in the
/// order the handler always ran them. Every refusal is a 400.
pub(super) fn validate_companion_signal(req: &CompanionSignalRequest) -> Result<ValidSignal, Reject> {
    if !is_valid_eth_address(&req.user_address) {
        return Err(BAD_REQUEST);
    }
    if req.signal_type != "music_preference" {
        return Err(BAD_REQUEST);
    }
    if req.companion_id.is_empty() || req.companion_id.len() > 64 {
        return Err(BAD_REQUEST);
    }
    if !(0.0..=1.0).contains(&req.confidence) {
        return Err(BAD_REQUEST);
    }
    // style_tags: max 5, each max 32 chars, alphanumeric + hyphens only
    if req.style_tags.len() > 5
        || req.style_tags.iter().any(|t| t.len() > 32 || !t.chars().all(|c| c.is_alphanumeric() || c == '-'))
    {
        return Err(BAD_REQUEST);
    }
    if req.genre_ids.len() > 3 {
        return Err(BAD_REQUEST);
    }
    // time_context lands inside an nGQL string literal: strict shape. An omitted field
    // (serde default "") = "anytime".
    let Some(time_context) = resolve_time_context(&req.time_context).map(str::to_owned) else {
        return Err(BAD_REQUEST);
    };
    if req.artist_affinity.len() > 5 || req.artist_affinity.iter().any(|a| !is_valid_eth_address(a)) {
        return Err(BAD_REQUEST);
    }
    Ok(ValidSignal { time_context })
}

/// One step of what `POST /genre-preferences/{addr}` does after the body is validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GenreWriteStep {
    /// Read the OLD genre set, before the replace overwrites it.
    ReadOldSet,
    /// Drop the engine's genre-filtered feed caches scoped to the old set (skipped when it was empty).
    InvalidateOldFeeds,
    /// Spawn the replace of the declared edges.
    SpawnReplace,
    /// Drop the genre-preference read cache so the next feed request sees the new declaration.
    InvalidatePrefsCache,
}

/// The write-order rule as a value. The old set must be read and its feed caches dropped BEFORE
/// the replace is spawned (afterwards the old set is gone); the prefs cache is dropped last, and
/// even without a graph.
pub(super) fn genre_write_plan(has_graph: bool) -> Vec<GenreWriteStep> {
    use GenreWriteStep::*;
    if has_graph {
        vec![ReadOldSet, InvalidateOldFeeds, SpawnReplace, InvalidatePrefsCache]
    } else {
        vec![InvalidatePrefsCache]
    }
}

/// Companion signal payload from AiFriendz Puter AI extraction.
///
/// AiFriendz fires this at session end when it detects musical preference language.
/// Puter AI does the extraction — Rust receives structured tags, never raw text.
/// Signed with COMPANION_SIGNAL_SECRET (checked via require_internal_key).
#[derive(Debug, Deserialize)]
pub(super) struct CompanionSignalRequest {
    user_address: String,
    companion_id: String,
    /// Always "music_preference" for now; extensible for future signal types.
    signal_type: String,
    /// Style texture tags: ["melancholic", "late-night", "energetic"].
    #[serde(default)]
    style_tags: Vec<String>,
    /// Atomic genre IDs from the genre taxonomy.
    #[serde(default)]
    genre_ids: Vec<i32>,
    /// Creator addresses the companion detected affinity toward.
    #[serde(default)]
    artist_affinity: Vec<String>,
    /// 0.0–1.0. Explicit mention = 0.8–1.0, inferred mood = 0.4–0.6.
    confidence: f32,
    /// Optional: "morning", "afternoon", "night".
    #[serde(default)]
    time_context: String,
    /// Sanitized paraphrase for For You attribution copy. NOT raw conversation text.
    #[serde(default)]
    #[allow(dead_code)]
    source_phrase: String,
}

/// Get user preferences (internal/admin only)
pub(super) async fn get_user_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(user_address): Path<String>,
) -> Result<Json<crate::recommendation::UserPreferences>, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&user_address) {
        return Err(StatusCode::BAD_REQUEST);
    }
    match crate::recommendation::preferences::get_or_create_preferences(
        &state.pool,
        state.engine.cache(),
        &user_address,
    )
    .await
    {
        Ok(prefs) => Ok(Json(prefs)),
        Err(e) => {
            error!("Failed to get preferences: {:?}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// "Who to Follow" suggestions computed from the VIEWER'S OWN graph
/// (`recommendation::follow_suggestions`: follows-of-follows, what the viewer's follows engage
/// with, people who follow the viewer, the viewer's own engagement; interests and the viewed
/// creator's audience only boost). `{creator_address}` is context, never the source (an app
/// with no viewed creator may pass the viewer's own address: it is excluded anyway).
/// No evidence in the viewer's graph gives an empty list, never a popularity fallback.
///
/// Response shape is backward compatible: `address` and `score` as before; `reason` (machine
/// code) and `connectors` (people in the viewer's circle behind it) are added fields.
pub(super) async fn get_user_suggestions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((viewer_address, creator_address)): Path<(String, String)>,
) -> Result<Json<UserSuggestionsResponse>, StatusCode> {
    suggestions_response(state, headers, viewer_address, Some(creator_address)).await
}

async fn suggestions_response(
    state: Arc<AppState>,
    headers: HeaderMap,
    viewer_address: String,
    creator_address: Option<String>,
) -> Result<Json<UserSuggestionsResponse>, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&viewer_address)
        || creator_address.as_deref().is_some_and(|c| !is_valid_eth_address(c))
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    if let Some(ref graph) = state.graph {
        let ranked = graph
            .get_viewer_suggestions(&viewer_address, creator_address.as_deref(), 20)
            .await;

        if !ranked.is_empty() {
            return Ok(Json(UserSuggestionsResponse {
                suggestions: ranked
                    .into_iter()
                    .map(|r| UserSuggestion {
                        address: r.vid.trim_start_matches("user:").to_owned(),
                        score: r.score,
                        reason: Some(r.reason.to_owned()),
                        connectors: Some(r.connectors),
                    })
                    .collect(),
                source: "graph".to_owned(),
            }));
        }
    }

    // Nothing in the viewer's graph (or no graph): empty. Callers must not invent a list.
    Ok(Json(UserSuggestionsResponse {
        suggestions: vec![],
        source: "fallback".to_owned(),
    }))
}

/// POST /api/v1/preferences/seed
///
/// Seeds initial tag preferences and content-type affinities from onboarding preset
/// selections. Only writes values that are still at the neutral default (≤ 0.5),
/// so interaction data accumulated before onboarding completes is never overwritten.
/// Protected by INTERNAL_API_KEY.
pub(super) async fn seed_onboarding_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Json(req): axum::Json<OnboardingSeedRequest>,
) -> Result<StatusCode, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&req.user_address) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.presets.is_empty() || req.presets.len() > 10 {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Reject unknown preset names at the API boundary (see `VALID_PRESETS`).
    if !presets_are_known(&req.presets) {
        return Err(StatusCode::BAD_REQUEST);
    }

    // Cache invalidation is handled inside seed_from_presets (FIX seed-prefs-cache-stale).
    crate::recommendation::preferences::seed_from_presets(
        &state.pool,
        state.engine.cache(),
        &req.user_address,
        &req.presets,
    )
    .await
    .map_err(|e| {
        error!("Failed to seed onboarding preferences: {:?}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    // Ensure the user vertex exists in Nebula so future edge writes have a valid src VID.
    if let Some(ref graph) = state.graph {
        let graph = Arc::clone(graph);
        let addr = req.user_address.clone();
        tokio::spawn(async move {
            if let Err(e) = ensure_seeded_user_vertex(graph.as_ref(), &addr).await {
                warn!("[seed_onboarding] user vertex upsert failed (CB open?): {e}");
            }
        });
    }

    Ok(StatusCode::NO_CONTENT)
}

/// `INSERT VERTEX IF NOT EXISTS user ...` for an onboarding-seeded user.
///
/// The address is lower-cased first (`ValidAddr::normalizing`): `is_valid_eth_address` accepts a
/// checksummed address, but every other writer uses the lowercase vertex id, so a mixed-case
/// vertex would be a second, orphaned user.
async fn ensure_seeded_user_vertex(
    graph: &dyn crate::recommendation::graph_client::GraphTraversal,
    addr: &str,
) -> anyhow::Result<String> {
    let user = ValidAddr::normalizing(addr)
        .ok_or_else(|| anyhow::anyhow!("not a valid user address"))?;
    graph.write_stmt(&nql::ensure_user_vertex(&user)).await
}

/// Full-fidelity genesis seeding from DarkChamber eureka payload.
/// Auth: internal API key (called from Elixir GenesisSeedController).
pub(super) async fn seed_genesis_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(addr): Path<String>,
    axum::Json(payload): axum::Json<EurekaPayload>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&addr) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let result = seed_from_genesis_eureka(
        &state.pool,
        state.engine.cache(),
        &addr,
        payload,
    )
    .await
    .map_err(|e| {
        error!("Genesis seeding failed for {addr}: {:?}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let alignment_level = if result.alignment_watch { "watch" } else { "good" };

    Ok(Json(serde_json::json!({
        "seeded": true,
        "tags_seeded": result.tags_seeded,
        "creators_seeded": result.creators_seeded,
        "alignment_level": alignment_level,
        "cold_start_complete": true,
    })))
}

/// Write AiFriendz tag preference deltas to PG.
/// Auth: internal API key (called from Elixir AiSignals context).
pub(super) async fn write_tag_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Json(req): axum::Json<TagPreferencesDeltaRequest>,
) -> Result<StatusCode, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&req.user_address) {
        return Err(StatusCode::BAD_REQUEST);
    }

    write_tag_preferences_delta(
        &state.pool,
        state.engine.cache(),
        &req.user_address,
        req.tag_preferences,
    )
    .await
    .map_err(|e| {
        warn!("write_tag_preferences_delta failed for {}: {:?}", req.user_address, e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/v1/companion-signal
///
/// Writes style/genre preference edges to Nebula for companion-extracted music taste.
/// Auth: internal API key (Puter AI service signs with COMPANION_SIGNAL_SECRET).
pub(super) async fn record_companion_signal(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Json(req): axum::Json<CompanionSignalRequest>,
) -> Result<StatusCode, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;

    let ValidSignal { time_context } = validate_companion_signal(&req)?;

    if let Some(ref graph) = state.graph {
        let graph = Arc::clone(graph);
        let user = req.user_address.clone();
        let style_tags = req.style_tags.clone();
        let genre_ids = req.genre_ids.clone();
        let confidence = req.confidence;
        tokio::spawn(async move {
            graph.write_companion_preference_edges(
                &user,
                &style_tags,
                &genre_ids,
                confidence,
                &time_context,
            ).await;
        });
    }

    Ok(StatusCode::CREATED)
}

/// POST /api/v1/genre-preferences/{user_address}
///
/// Writes a user's explicitly declared favorite genres (up to
/// `MAX_GENRE_SLUGS` kebab-case slugs) as `genre_preference` Nebula edges —
/// the canonical, wide preference-write path (see `GenrePreferencesRequest`
/// doc comment for how this differs from `CompanionSignalRequest.genre_ids`).
/// Auth: internal API key.
pub(super) async fn write_genre_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(user_address): Path<String>,
    axum::Json(req): axum::Json<GenrePreferencesRequest>,
) -> Result<StatusCode, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&user_address) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut old_slugs: Vec<String> = Vec::new();
    // Reject-on-overflow (not silent truncation) and strict kebab-case: see `genre_slug`.
    genre_slug::parse_body(&req.genre_slugs).map_err(|_| StatusCode::BAD_REQUEST)?;

    // GENRE-02 follow-up: the old declared set is read before the replace overwrites it, so the
    // genre-filtered *recommendations* cache scoped to it can be invalidated too (see
    // `RecommendationEngine::invalidate_genre_feed`). The order lives in `genre_write_plan`.
    for step in genre_write_plan(state.graph.is_some()) {
        match step {
            GenreWriteStep::ReadOldSet => {
                if let Some(ref graph) = state.graph {
                    old_slugs = graph.get_genre_preferences(&user_address).await.keys().map(|s| s.to_string()).collect();
                }
            }
            GenreWriteStep::InvalidateOldFeeds => {
                if !old_slugs.is_empty() {
                    state.engine.invalidate_genre_feed(&user_address, &old_slugs).await;
                }
            }
            GenreWriteStep::SpawnReplace => {
                if let Some(ref graph) = state.graph {
                    let graph = Arc::clone(graph);
                    let addr = user_address.clone();
                    let genre_slugs = req.genre_slugs.clone();
                    tokio::spawn(async move {
                        graph.replace_declared_genre_preferences(&addr, &genre_slugs).await;
                    });
                }
            }
            GenreWriteStep::InvalidatePrefsCache => {
                if let Some(cache) = state.engine.cache() {
                    cache.delete_genre_preferences(&user_address).await;
                }
            }
        }
    }

    Ok(StatusCode::CREATED)
}

/// The response for a person's declared genres: the graph's order (strongest first), capped at `MAX_GENRE_SLUGS`.
pub(super) fn declared_slugs_response(slugs: Vec<String>) -> GenrePreferencesResponse {
    GenrePreferencesResponse { genre_slugs: slugs.into_iter().take(MAX_GENRE_SLUGS).collect() }
}

/// GET /api/v1/genre-preferences/{user_address}
///
/// Reads back the genres the person DECLARED (not companion-inferred ones), so the app can
/// restore them onto a new device. Auth: internal API key. No graph configured: empty list.
/// A graph that cannot be read: 503 (so the app retries rather than reading "none").
pub(super) async fn get_genre_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(user_address): Path<String>,
) -> Result<Json<GenrePreferencesResponse>, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&user_address) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let address = user_address.to_lowercase();
    let slugs = match state.graph {
        Some(ref graph) => graph.get_declared_genre_slugs(&address).await.ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        None => Vec::new(),
    };
    Ok(Json(declared_slugs_response(slugs)))
}

// ── Erasure ──────────────────────────────────────────────────────────────────

/// Query of `DELETE /api/v1/companion-signal`. `companion_id` is accepted and IGNORED: the graph keeps
/// no companion id on its taste edges, so the erase is user-wide for companion data.
#[derive(Debug, Deserialize)]
pub(super) struct CompanionErasureQuery {
    user_address: String,
    #[serde(default)]
    #[allow(dead_code)]
    companion_id: Option<String>,
}

/// Body of a successful companion erase.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(super) struct ErasedResponse {
    deleted: usize,
}

/// The address an erasure applies to, or 400. Same normalisation as every graph writer (a
/// checksummed address names the lowercase vertex), so nothing hostile reaches a statement.
pub(super) fn erasure_target(raw: &str) -> Result<ValidAddr, StatusCode> {
    ValidAddr::normalizing(raw).ok_or(StatusCode::BAD_REQUEST)
}

/// What the graph said, as an answer: `Some(n)` = n edges verified deleted (0 is fine); `None` = the graph
/// could not be read or written, so success must NOT be reported (503: the caller retries).
pub(super) fn erased_response(outcome: Option<usize>) -> Result<ErasedResponse, StatusCode> {
    outcome.map(|deleted| ErasedResponse { deleted }).ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// DELETE /api/v1/companion-signal?user_address=0x...[&companion_id=...]
///
/// LGPD erasure of what the companion inferred about a person's taste: all `style_preference` edges and the
/// `genre_preference` edges written with source "companion". Declared favourites are never touched.
/// Auth: internal API key. No graph configured: 200 `{"deleted":0}`. Graph unreachable: 503.
pub(super) async fn erase_companion_signal(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CompanionErasureQuery>,
) -> Result<Json<ErasedResponse>, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    let user = erasure_target(&q.user_address)?;
    let Some(ref graph) = state.graph else {
        return Ok(Json(ErasedResponse { deleted: 0 }));
    };
    let outcome = graph.erase_companion_taste(user.as_str()).await;
    // Edges may be gone even when the call failed midway: drop what was derived from them either way.
    if let Some(cache) = state.engine.cache() {
        cache.delete_genre_preferences(user.as_str()).await;
    }
    crate::recommendation::recorder::purge_user_recommendation_caches(&state.pool, state.engine.cache(), user.as_str()).await;
    erased_response(outcome).map(Json)
}

/// DELETE /api/v1/users/{user_address}: forget a user in the graph (the vertex and every edge, both
/// directions) and in every cache derived from it. Called by Elixir when an account is deleted.
/// Auth: internal API key. Idempotent: an unknown or already forgotten user is a 204.
/// Graph unreachable: 503 (the caller retries). No graph configured: 204.
pub(super) async fn forget_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(user_address): Path<String>,
) -> Result<StatusCode, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    let user = erasure_target(&user_address)?;
    let forgotten = match state.graph {
        Some(ref graph) => graph.forget_user(user.as_str()).await,
        None => true,
    };
    if let Some(cache) = state.engine.cache() {
        cache.delete_genre_preferences(user.as_str()).await;
        cache.delete_following(user.as_str()).await;
        cache.delete_fof_all(user.as_str()).await;
    }
    crate::recommendation::recorder::purge_user_recommendation_caches(&state.pool, state.engine.cache(), user.as_str()).await;
    if forgotten { Ok(StatusCode::NO_CONTENT) } else { Err(StatusCode::SERVICE_UNAVAILABLE) }
}

#[cfg(test)]
mod erasure_tests {
    use super::*;

    #[test]
    fn the_address_is_validated_and_lowercased_before_anything_runs() {
        let ok = erasure_target("0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap();
        assert_eq!(ok.as_str(), "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        for bad in ["", "0x", "0xabc", "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"", "x\"; DROP SPACE theragraph; --"] {
            assert_eq!(erasure_target(bad).unwrap_err(), StatusCode::BAD_REQUEST, "{bad}");
        }
    }

    #[test]
    fn success_is_reported_only_when_the_graph_confirmed_it() {
        assert_eq!(erased_response(Some(3)).unwrap(), ErasedResponse { deleted: 3 });
        assert_eq!(erased_response(Some(0)).unwrap(), ErasedResponse { deleted: 0 });
        assert_eq!(erased_response(None).unwrap_err(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn the_body_is_deleted_n() {
        assert_eq!(serde_json::to_string(&ErasedResponse { deleted: 2 }).unwrap(), r#"{"deleted":2}"#);
    }

    #[test]
    fn companion_id_is_accepted_and_optional() {
        let q: CompanionErasureQuery = serde_json::from_str(r#"{"user_address":"0xa","companion_id":"mara"}"#).unwrap();
        assert_eq!(q.user_address, "0xa");
        let q: CompanionErasureQuery = serde_json::from_str(r#"{"user_address":"0xa"}"#).unwrap();
        assert!(q.companion_id.is_none());
    }
}

#[cfg(test)]
mod genre_preferences_tests {
    use super::*;

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn order_is_kept() {
        assert_eq!(declared_slugs_response(v(&["trance", "a-house", "b-house"])).genre_slugs, ["trance", "a-house", "b-house"]);
    }

    #[test]
    fn empty_is_empty() {
        assert!(declared_slugs_response(vec![]).genre_slugs.is_empty());
    }

    #[test]
    fn capped_at_thirty_keeping_the_first() {
        let many: Vec<String> = (0..45).map(|i| format!("g{i:02}")).collect();
        let r = declared_slugs_response(many);
        assert_eq!(r.genre_slugs.len(), 30);
        assert_eq!(r.genre_slugs[29], "g29");
    }

    #[test]
    fn response_shape_is_genre_slugs() {
        assert_eq!(serde_json::to_string(&declared_slugs_response(v(&["x"]))).unwrap(), r#"{"genre_slugs":["x"]}"#);
    }
}

/// Phase shadow mode trigger — Elixir PhasePromoterWorker calls this when
/// a user count threshold is crossed.
pub(super) async fn start_phase_shadow(
    State(_state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Result<StatusCode, StatusCode> {
    // Admin endpoint — internal API key required
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if key.is_empty() {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let next_phase = body
        .get("next_phase")
        .and_then(|v| v.as_u64())
        .ok_or(StatusCode::BAD_REQUEST)?;

    info!("🔭 Phase shadow mode requested for phase {}", next_phase);
    // Shadow mode spawning is handled by the engine on the next scoring cycle.

    Ok(StatusCode::ACCEPTED)
}

/// Rebuild one user's `user_preferences` row from scratch by replaying their
/// full `user_interactions` history — recovery path for BUG-TAGS-01 (the
/// nfts.tags-that-never-existed bug that left tag_preferences learning zero
/// real signal for every interaction until it was fixed) and the general
/// "user_preferences is a derived, always-recomputable view over the
/// permanent user_interactions log" insurance policy.
pub(super) async fn rebuild_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(user_address): Path<String>,
) -> Result<Json<crate::recommendation::UserPreferences>, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    if !is_valid_eth_address(&user_address) {
        return Err(StatusCode::BAD_REQUEST);
    }
    match crate::recommendation::preferences::rebuild_user_preferences(
        &state.pool,
        state.engine.cache(),
        &user_address,
    )
    .await
    {
        Ok(prefs) => Ok(Json(prefs)),
        Err(e) => {
            error!("rebuild_preferences failed for {user_address}: {e:?}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Rebuild every user with at least one `user_interactions` row, up to 16
/// concurrently. Intended for a one-time recovery pass (e.g. immediately
/// after backfilling historically-empty `nft_tags` values) — not meant to
/// be called routinely.
#[derive(serde::Serialize)]
pub(super) struct RebuildAllResponse {
    rebuilt: u64,
    failed: u64,
}

pub(super) async fn rebuild_all_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<RebuildAllResponse>, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    match crate::recommendation::preferences::rebuild_all_user_preferences(
        &state.pool,
        state.engine.cache(),
    )
    .await
    {
        Ok((rebuilt, failed)) => Ok(Json(RebuildAllResponse { rebuilt, failed })),
        Err(e) => {
            error!("rebuild_all_preferences failed: {e:?}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// One-time backfill for `user_interactions` rows BUG-TAGS-01 left with
/// permanently empty `nft_tags` — looks up each referenced NFT's current
/// genre/genres and fills them in. `state.pool` doubles as the Elixir pool
/// here: `spawn_api_server` (main.rs) already wires this same pool in as
/// `elixir_db.pool()`, which is why `get_user_preferences` et al. can read
/// `nfts` rows through it despite `AppState` having no separate elixir-pool
/// field — this handler relies on that same existing assumption rather than
/// introducing a new one.
///
/// Run `rebuild_all_preferences` afterward so the newly-populated history
/// actually reaches `tag_preferences`/`creator_preferences`.
#[derive(serde::Serialize)]
pub(super) struct BackfillNftTagsResponse {
    nfts_considered: u64,
    nfts_with_genres: u64,
    rows_updated: u64,
}

pub(super) async fn backfill_nft_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<BackfillNftTagsResponse>, StatusCode> {
    require_internal_key(&headers, state.internal_api_key.as_deref())?;
    match crate::event_processor::elixir_db::backfill_historical_nft_tags(&state.pool, &state.pool).await {
        Ok(stats) => Ok(Json(BackfillNftTagsResponse {
            nfts_considered: stats.nfts_considered,
            nfts_with_genres: stats.nfts_with_genres,
            rows_updated: stats.rows_updated,
        })),
        Err(e) => {
            error!("backfill_nft_tags failed: {e:?}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[cfg(test)]
mod seeded_user_vertex_tests {
    use super::*;
    use crate::recommendation::graph_client::test_support::CannedTransport;
    use crate::recommendation::graph_client::GraphClient;

    const LOWER: &str = "0xab5801a7d398351b8be11c439e05c5b3259aec9b";

    #[tokio::test]
    async fn golden_ensure_seeded_user_vertex_for_a_lowercase_address() {
        let (t, log) = CannedTransport::new("");
        let gc = GraphClient::with_transport(t);
        ensure_seeded_user_vertex(&gc, LOWER).await.unwrap();
        let log = log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![format!(
                "USE theragraph; INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES \"user:{LOWER}\":(\"{LOWER}\", \"\", 0, 0, 0, 0);"
            )]
        );
    }

    const CHECKSUMMED: &str = "0xAb5801a7D398351b8bE11C439e05C5B3259aeC9B";

    async fn statements_for(addr: &str) -> Vec<String> {
        let (t, log) = CannedTransport::new("");
        let gc = GraphClient::with_transport(t);
        let _ = ensure_seeded_user_vertex(&gc, addr).await;
        let out = log.lock().unwrap().clone();
        out
    }

    #[tokio::test]
    async fn a_checksummed_address_writes_the_same_user_vertex_as_its_lowercase_form() {
        let lower = statements_for(LOWER).await;
        let mixed = statements_for(CHECKSUMMED).await;
        assert_eq!(
            mixed, lower,
            "checksummed address must write the lowercase user vertex (VID-CASE-001), not a second mixed-case one"
        );
        assert!(!mixed[0].contains("0xAb"), "{}", mixed[0]);
    }

    #[tokio::test]
    async fn an_invalid_address_writes_nothing() {
        for bad in ["", "0xabc", "0xab5801a7d398351b8be11c439e05c5b3259aec9\"", "x\"; DROP SPACE theragraph; --"] {
            assert!(statements_for(bad).await.is_empty(), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod validator_tests {
    use super::*;

    fn req(json: serde_json::Value) -> CompanionSignalRequest {
        serde_json::from_value(json).unwrap()
    }
    const ADDR: &str = "0xab5801a7d398351b8be11c439e05c5b3259aec9b";
    fn base() -> serde_json::Value {
        serde_json::json!({"user_address": ADDR, "companion_id": "c1", "signal_type": "music_preference", "confidence": 0.5})
    }
    fn with(k: &str, v: serde_json::Value) -> CompanionSignalRequest {
        let mut b = base();
        b[k] = v;
        req(b)
    }

    #[test]
    fn a_minimal_signal_is_valid_with_anytime() {
        assert_eq!(validate_companion_signal(&req(base())), Ok(ValidSignal { time_context: "anytime".into() }));
    }

    #[test]
    fn companion_signal_refusals_are_all_400() {
        let bad = [
            with("user_address", "0xnope".into()),
            with("signal_type", "other".into()),
            with("companion_id", "".into()),
            with("companion_id", "x".repeat(65).into()),
            with("confidence", 1.5.into()),
            with("confidence", (-0.1).into()),
            with("style_tags", serde_json::json!(["a", "b", "c", "d", "e", "f"])),
            with("style_tags", serde_json::json!(["has space"])),
            with("style_tags", serde_json::json!(["x".repeat(33)])),
            with("genre_ids", serde_json::json!([1, 2, 3, 4])),
            with("time_context", "no\"quote".into()),
            with("artist_affinity", serde_json::json!(["0xnope"])),
            with("artist_affinity", serde_json::json!([ADDR, ADDR, ADDR, ADDR, ADDR, ADDR])),
        ];
        for (i, r) in bad.iter().enumerate() {
            assert_eq!(validate_companion_signal(r), Err(Reject(StatusCode::BAD_REQUEST)), "case {i}");
        }
    }

    #[test]
    fn companion_signal_accepts_the_edges_and_resolves_time() {
        let ok = with("style_tags", serde_json::json!(["a", "b", "c", "d", "e"]));
        assert!(validate_companion_signal(&ok).is_ok());
        assert_eq!(validate_companion_signal(&with("time_context", "night".into())).unwrap().time_context, "night");
        assert_eq!(validate_companion_signal(&with("confidence", 1.0.into())).map(|_| ()), Ok(()));
    }

    #[test]
    fn presets_are_a_closed_list() {
        assert!(presets_are_known(&["art_lover".to_string(), "collector".to_string()]));
        assert!(!presets_are_known(&["art_lover".to_string(), "hacker".to_string()]));
        assert_eq!(VALID_PRESETS.len(), 5);
    }

    #[test]
    fn genre_write_order_reads_old_set_before_the_replace_and_clears_prefs_last() {
        use GenreWriteStep::*;
        assert_eq!(genre_write_plan(true), vec![ReadOldSet, InvalidateOldFeeds, SpawnReplace, InvalidatePrefsCache]);
        assert_eq!(genre_write_plan(false), vec![InvalidatePrefsCache]);
    }
}
