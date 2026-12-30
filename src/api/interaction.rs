use axum::{
    extract::State,
    http::StatusCode,
};
use sqlx::PgPool;
use std::sync::Arc;
use tracing::warn;

use crate::contract::MIN_LISTEN_MS;
use crate::event_processor::elixir_db::nft_metadata;
use crate::recommendation::{
    graph_client::GraphTraversal,
    preferences::{record_interaction, InteractionEvent, InteractionType},
    recorder::{
        creator_affinity_delta, record_view_batch, sync_creator_affinity_delta_to_prefs,
        sync_creator_affinity_to_prefs, MAX_VIEW_BATCH,
    },
};
use super::{
    ApiError, AppState, InteractionBatchRequest, InteractionRequest,
    parse_address,
    MAX_NFT_ID_LEN, MAX_SOURCE_LEN, MAX_CONTRACT_TYPE_LEN, MAX_TAG_LEN, MAX_TAGS,
    MAX_COMMENT_TEXT_LEN,
};

/// The action that is about a person and not a work: their page was seen. It teaches creator affinity and nothing else
/// (there is no work to record a row or a graph view edge against).
const PROFILE_VIEW: &str = "profile_view";

/// Reject negative durations and cap at 1 hour. Without the upper bound,
/// a large i64 literal (valid JSON) causes a silent as-u32 wrap after / 1000,
/// writing a fabricated dwell-time of decades onto the Nebula view_event edge
/// and inflating FoF scores for any content the caller views — exploitable by
/// any holder of INTERNAL_API_KEY.
const MAX_VIEW_DURATION_MS: i64 = 3_600_000;

fn validate_duration(req: &InteractionRequest) -> Result<(), StatusCode> {
    if req.view_duration_ms.map(|d| !(0..=MAX_VIEW_DURATION_MS).contains(&d)).unwrap_or(false) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

/// A profile view as `(viewer, person seen, seconds)`, both addresses lowercased.
fn validate_profile_view(req: &InteractionRequest) -> Result<(String, String, u32), StatusCode> {
    let viewer = parse_address(&req.user_address)?.as_str().to_lowercase();
    let seen = req.nft_creator_address.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let seen = parse_address(seen)?.as_str().to_lowercase();
    if viewer == seen {
        return Err(StatusCode::BAD_REQUEST);
    }
    validate_duration(req)?;
    let seconds = (req.view_duration_ms.unwrap_or(0) / 1000) as u32;
    Ok((viewer, seen, seconds))
}

/// The event for one action on a work. The work is looked up here, so its type, creator and tags come from the work
/// whatever the caller sent; only a work the database does not hold yet (or a failed read) keeps the caller's own.
async fn work_event(pool: &PgPool, req: &InteractionRequest, interaction_type: InteractionType) -> InteractionEvent {
    let mut event = InteractionEvent {
        user_address: req.user_address.clone(),
        nft_id: req.nft_id.clone(),
        interaction_type,
        view_duration_ms: req.view_duration_ms,
        pct_played: req.pct_played,
        source: req.source.clone(),
        nft_contract_type: req.nft_contract_type.clone(),
        nft_creator_address: req.nft_creator_address.clone(),
        nft_tags: req.nft_tags.clone().unwrap_or_default(),
        tag_enrichment: Default::default(),
        // API interactions are not replayed; no dedup key needed here.
        event_id: None,
    };
    let Ok(nft_id) = uuid::Uuid::parse_str(&req.nft_id) else { return event };
    match nft_metadata(pool, &nft_id).await {
        Ok(Some(work)) => {
            event.nft_contract_type = Some(work.contract_type);
            event.nft_creator_address = Some(work.creator_address.to_lowercase()).filter(|c| !c.is_empty());
            event.nft_tags = work.tags.into_iter().filter(|t| t.len() <= MAX_TAG_LEN).take(MAX_TAGS).collect();
        }
        Ok(None) => {}
        Err(e) => warn!("interaction intake: could not read work {nft_id}: {e}"),
    }
    event
}

/// Validate one interaction request and return its parsed type. Shared by the single and the batch handler so both
/// enforce exactly the same limits (addresses, duration cap, UUID, field lengths, listen minimums).
fn validate_interaction(req: &InteractionRequest) -> Result<InteractionType, StatusCode> {
    // Validate required address fields. Only validated here: the request's own spelling keeps
    // flowing on, because the graph event ids built from it (`lk:{user}:{nft}`, ...) are persisted
    // idempotency keys and folding the case would change them for a checksummed caller.
    parse_address(&req.user_address)?;
    if let Some(ref creator) = req.nft_creator_address {
        parse_address(creator)?;
    }
    validate_duration(req)?;

    // TAG-S27-12: validate UUID format before accepting nft_id to prevent garbage
    // from reaching user_interactions / nft_features lookups.
    uuid::Uuid::parse_str(&req.nft_id).map_err(|_| StatusCode::BAD_REQUEST)?;

    // Clamp string field lengths to prevent oversized DB writes
    if req.nft_id.len() > MAX_NFT_ID_LEN {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.source.as_deref().map(|s| s.len()).unwrap_or(0) > MAX_SOURCE_LEN {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.nft_contract_type.as_deref().map(|s| s.len()).unwrap_or(0) > MAX_CONTRACT_TYPE_LEN {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(ref tags) = req.nft_tags {
        if tags.len() > MAX_TAGS || tags.iter().any(|t| t.len() > MAX_TAG_LEN) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    if req.comment_text.as_deref().map(|s| s.len()).unwrap_or(0) > MAX_COMMENT_TEXT_LEN {
        return Err(StatusCode::BAD_REQUEST);
    }

    let interaction_type = req.interaction_type.parse::<InteractionType>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    // Listen-specific validation (David Pedersen: gate in extractor, not business logic).
    if interaction_type == InteractionType::Listen {
        // 30s minimum — Spotify royalty threshold; below this a listen is a skip.
        if req.view_duration_ms.unwrap_or(0) < MIN_LISTEN_MS {
            return Err(StatusCode::BAD_REQUEST);
        }
        if let Some(pct) = req.pct_played {
            if !(0.0..=1.0).contains(&pct) {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
    }

    Ok(interaction_type)
}

/// Record a user interaction
pub(super) async fn record_user_interaction(
    State(state): State<Arc<AppState>>,
    axum::Json(req): axum::Json<InteractionRequest>,
) -> Result<StatusCode, ApiError> {
    if req.interaction_type == PROFILE_VIEW {
        return record_profile_view(&state, &req).await;
    }
    let interaction_type = validate_interaction(&req)?;
    let event = work_event(&state.pool, &req, interaction_type).await;

    // Fire graph edge writes in the background — never blocks the response.
    // RS-03: use task_tracker.spawn() when available so shutdown can drain these
    // writes before the process exits (prevents orphaned Nebula writes).
    if let Some(ref graph) = state.graph {
        let write_fut = dispatch_graph_interaction(
            Arc::clone(graph),
            state.pool.clone(),
            interaction_type,
            req.user_address.clone(),
            req.nft_id.clone(),
            event.nft_creator_address.clone(),
            req.view_duration_ms,
            req.pct_played,
            req.comment_text.clone().unwrap_or_default(),
        );
        if let Some(ref tracker) = state.task_tracker {
            tracker.spawn(write_fut);
        } else {
            tokio::spawn(write_fut);
        }
    }

    record_interaction(&state.pool, event, state.engine.cache())
        .await
        .map_err(|e| ApiError::failed("record interaction", e))?;
    Ok(StatusCode::CREATED)
}

async fn record_profile_view(state: &AppState, req: &InteractionRequest) -> Result<StatusCode, ApiError> {
    let (viewer, seen, seconds) = validate_profile_view(req)?;
    if let Some(ref graph) = state.graph {
        let (graph, viewer, seen) = (Arc::clone(graph), viewer.clone(), seen.clone());
        let write_fut = async move { graph.write_creator_affinity(&viewer, &seen, seconds).await };
        if let Some(ref tracker) = state.task_tracker {
            tracker.spawn(write_fut);
        } else {
            tokio::spawn(write_fut);
        }
    }
    // The delta is an UPDATE: a viewer with no preference row yet gets one first.
    crate::recommendation::preferences::get_or_create_preferences(&state.pool, state.engine.cache(), &viewer)
        .await
        .map_err(|e| ApiError::failed("read preferences", e))?;
    sync_creator_affinity_to_prefs(&state.pool, &viewer, &seen, seconds)
        .await
        .map_err(|e| ApiError::failed("record profile view", e))?;
    if let Some(cache) = state.engine.cache() {
        cache.delete_user_prefs(&viewer).await;
    }
    Ok(StatusCode::CREATED)
}

/// Record a batch of VIEW interactions in one request (the client coalesces the views of a short window).
///
/// Only views are accepted here; anything else in the batch (a like, a purchase...), an event of another user than the
/// first, or an event failing the single path's validation is skipped and counted, never recorded. The response says
/// how many were recorded and how many skipped. A batch with nothing valid is a 400.
pub(super) async fn record_user_view_batch(
    State(state): State<Arc<AppState>>,
    axum::Json(batch): axum::Json<InteractionBatchRequest>,
) -> Result<(StatusCode, axum::Json<serde_json::Value>), ApiError> {
    if batch.interactions.is_empty() || batch.interactions.len() > MAX_VIEW_BATCH {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let total = batch.interactions.len();
    let user = batch.interactions[0].user_address.to_lowercase();

    let mut events: Vec<InteractionEvent> = Vec::with_capacity(total);
    for req in &batch.interactions {
        let valid = req.user_address.to_lowercase() == user
            && matches!(validate_interaction(req), Ok(InteractionType::View));
        if !valid {
            continue;
        }
        events.push(InteractionEvent {
            user_address: req.user_address.clone(),
            nft_id: req.nft_id.clone(),
            interaction_type: InteractionType::View,
            view_duration_ms: req.view_duration_ms,
            pct_played: req.pct_played,
            source: req.source.clone(),
            nft_contract_type: req.nft_contract_type.clone(),
            nft_creator_address: req.nft_creator_address.clone(),
            nft_tags: req.nft_tags.clone().unwrap_or_default(),
            tag_enrichment: Default::default(),
            event_id: None,
        });
    }
    if events.is_empty() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let skipped = total - events.len();

    // Graph edge writes run in the background, never blocking the response: the same Nebula writes as one view each,
    // but ONE task for the batch, and the Postgres creator-preference sync summed per creator.
    if let Some(ref graph) = state.graph {
        let write_fut = dispatch_graph_view_batch(Arc::clone(graph), state.pool.clone(), user.clone(), events.clone());
        if let Some(ref tracker) = state.task_tracker {
            tracker.spawn(write_fut);
        } else {
            tokio::spawn(write_fut);
        }
    }

    let recorded = record_view_batch(&state.pool, events, state.engine.cache())
        .await
        .map_err(|e| ApiError::failed("record view batch", e))?;
    Ok((
        StatusCode::CREATED,
        axum::Json(serde_json::json!({ "recorded": recorded, "skipped": skipped })),
    ))
}

/// Graph edge writes for a batch of views of one user: per view the same two Nebula writes as the single path
/// (`write_view_event` + `write_creator_affinity`, their per-call counters stay exact), and the Postgres
/// creator-preference sync applied ONCE per creator with the summed per-view deltas (additive, capped on the sum).
pub(super) async fn dispatch_graph_view_batch(
    graph: Arc<dyn GraphTraversal>,
    pool: PgPool,
    user: String,
    events: Vec<InteractionEvent>,
) {
    let mut creator_deltas: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for ev in &events {
        let dur_secs = ((ev.view_duration_ms.unwrap_or(0).max(0) / 1000) as u64).min(u32::MAX as u64) as u32;
        let event_id = format!("view:{}:{}", user, ev.nft_id);
        tokio::join!(
            graph.write_view_event(&user, &ev.nft_id, &event_id, dur_secs),
            async {
                if let Some(ref creator_addr) = ev.nft_creator_address {
                    graph.write_creator_affinity(&user, creator_addr, dur_secs).await;
                }
            },
        );
        if let (Some(creator_addr), Some(delta)) = (ev.nft_creator_address.as_ref(), creator_affinity_delta(dur_secs)) {
            *creator_deltas.entry(creator_addr.to_lowercase()).or_insert(0.0) += delta;
        }
    }
    for (creator, delta) in creator_deltas {
        if let Err(e) = sync_creator_affinity_delta_to_prefs(&pool, &user, &creator, delta).await {
            warn!("[dispatch] batched creator affinity sync failed: {e}");
        }
    }
}

/// Dispatch graph edge writes for a single interaction.
///
/// B-01: extracted from record_user_interaction so the mapping from InteractionType
/// to GraphTraversal calls is testable in isolation. Each arm uses a deterministic
/// event_id so retries are idempotent (NEBULA-006, S30-07).
pub(super) async fn dispatch_graph_interaction(
    graph: Arc<dyn GraphTraversal>,
    pool: PgPool,
    itype: InteractionType,
    user: String,
    nft_id: String,
    creator: Option<String>,
    duration_ms: Option<i64>,
    pct_played: Option<f32>,
    comment_text: String,
) {
    match itype {
        InteractionType::VidWatch => {
            let dur_secs = ((duration_ms.unwrap_or(0).max(0) / 1000) as u64)
                .min(7200_u64) as u32;
            let pct = pct_played.unwrap_or(0.0).clamp(0.0, 1.0);
            let event_id = format!("fw:{}:{}", user, nft_id);
            graph.write_vid_watch_edge(&user, &nft_id, &event_id, dur_secs, pct).await;
        }
        InteractionType::Listen => {
            // Spotify engineers: rate-limit Nebula writes to prevent loop-listener inflation.
            // Postgres still records every play for play-count accuracy; only the graph edge
            // is deduplicated within a 1h window per (user, nft_id) pair.
            // TODO(MUSIC-01): wire Redis cache check here when AppState exposes cache handle.
            let dur_secs = ((duration_ms.unwrap_or(0).max(0) / 1000) as u64)
                .min(u32::MAX as u64) as u32;
            let pct = pct_played.unwrap_or(0.0).clamp(0.0, 1.0);
            let event_id = format!("ml:{}:{}", user, nft_id);
            tokio::join!(
                graph.write_music_listen_edge(&user, &nft_id, &event_id, dur_secs, pct),
                async {
                    if let Some(ref creator_addr) = creator {
                        graph.write_music_creator_affinity(&user, creator_addr, dur_secs, pct).await;
                        if let Err(e) = crate::recommendation::recorder::sync_creator_affinity_to_prefs(
                            &pool, &user, creator_addr, dur_secs,
                        ).await {
                            warn!("[dispatch] music creator affinity sync failed: {e}");
                        }
                    }
                },
            );
        }
        InteractionType::View => {
            // Validated ≤ 3600 s at call site; saturating_as is belt-and-suspenders.
            let dur_secs = ((duration_ms.unwrap_or(0).max(0) / 1000) as u64)
                .min(u32::MAX as u64) as u32;
            let event_id = format!("view:{}:{}", user, nft_id);
            tokio::join!(
                graph.write_view_event(&user, &nft_id, &event_id, dur_secs),
                async {
                    if let Some(ref creator_addr) = creator {
                        graph.write_creator_affinity(&user, creator_addr, dur_secs).await;
                        // C1: bridge Nebula affinity signal to Postgres creator_preferences
                        if let Err(e) = crate::recommendation::recorder::sync_creator_affinity_to_prefs(
                            &pool, &user, creator_addr, dur_secs,
                        ).await {
                            warn!("[dispatch] creator affinity sync failed: {e}");
                        }
                    }
                },
            );
        }
        InteractionType::Comment => {
            let event_id = format!("cmt:{}:{}", user, nft_id);
            graph.write_comments_on(&user, &nft_id, &event_id, &comment_text).await;
        }
        // WIRE-01 / WIRE-03: write likes edge AND mark recommendation served.
        InteractionType::Like => {
            let event_id = format!("lk:{}:{}", user, nft_id);
            tokio::join!(
                graph.write_likes_edge(&user, &nft_id, &event_id, "like"),
                graph.mark_recommendation_served(&user, &nft_id),
            );
        }
        // WIRE-03: purchase closes the feedback loop AND writes the purchases edge.
        InteractionType::Purchase => {
            let event_id = format!("pur:{}:{}", user, nft_id);
            tokio::join!(
                graph.write_purchases_edge(&user, &nft_id, &event_id),
                graph.mark_recommendation_served(&user, &nft_id),
            );
        }
        // S30-05: Save/Unsave fell to `_ => {}` before this extraction.
        InteractionType::Save => {
            let event_id = format!("bm:{}:{}", user, nft_id);
            graph.write_bookmark_edge(&user, &nft_id, &event_id).await;
        }
        InteractionType::Unsave => {
            graph.delete_bookmark_edge(&user, &nft_id).await;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWER: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SEEN: &str = "0xbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbB";

    fn request(body: serde_json::Value) -> InteractionRequest {
        serde_json::from_value(body).expect("request")
    }

    #[test]
    fn a_profile_view_names_a_person_and_no_work() {
        let req = request(serde_json::json!({
            "user_address": VIEWER, "interaction_type": "profile_view",
            "nft_creator_address": SEEN, "view_duration_ms": 4200, "source": "profile_view",
        }));
        let (viewer, seen, seconds) = validate_profile_view(&req).expect("valid");
        assert_eq!((viewer.as_str(), seen.as_str(), seconds), (VIEWER, SEEN.to_lowercase().as_str(), 4));
    }

    #[test]
    fn a_profile_view_of_nobody_or_of_oneself_is_refused() {
        let nobody = request(serde_json::json!({ "user_address": VIEWER, "interaction_type": "profile_view" }));
        assert!(validate_profile_view(&nobody).is_err());
        let oneself = request(serde_json::json!({
            "user_address": VIEWER, "interaction_type": "profile_view", "nft_creator_address": VIEWER,
        }));
        assert!(validate_profile_view(&oneself).is_err());
    }

    #[test]
    fn an_action_on_a_work_still_needs_the_work() {
        let req = request(serde_json::json!({ "user_address": VIEWER, "interaction_type": "like" }));
        assert!(validate_interaction(&req).is_err());
    }

    // Live (runs only with DATABASE_URL): the caller sends the work and the action, nothing about the work.
    #[tokio::test]
    async fn the_intake_reads_type_creator_and_tags_from_the_work() {
        let Ok(url) = std::env::var("DATABASE_URL") else { return };
        let pool = PgPool::connect(&url).await.expect("connect");
        let id = crate::recommendation::test_works::insert(&pool, "music", SEEN, "Deep House", 0).await;

        let req = request(serde_json::json!({
            "user_address": VIEWER, "nft_id": id.to_string(), "interaction_type": "like",
            "nft_creator_address": VIEWER, "nft_tags": ["made-up"],
        }));
        let event = work_event(&pool, &req, InteractionType::Like).await;

        assert_eq!(event.nft_contract_type.as_deref(), Some("music"));
        assert_eq!(event.nft_creator_address.as_deref(), Some(SEEN.to_lowercase().as_str()));
        assert_eq!(event.nft_tags, vec!["deep-house".to_string()]);
        crate::recommendation::test_works::remove(&pool, &[id]).await;
    }
}
