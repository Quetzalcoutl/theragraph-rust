use super::*;
use std::sync::atomic::Ordering;
use super::circuit_breaker::CIRCUIT_OPEN_THRESHOLD;
use super::test_support::{CapturingTransport, FailingTransport};
use crate::recommendation::graph_transport::parse_nebula_table;
use crate::recommendation::schema_consts::{
    vid_user, vid_post, comment_rank,
    SPACE_THERAGRAPH,
    EDGE_FOLLOWS, EDGE_LIKES, EDGE_PURCHASES, EDGE_RECOMMENDED_TO,
    EDGE_COMMENTS_ON, EDGE_BOOKMARKED,
    PROP_WEIGHT, PROP_EVENT_ID, PROP_FOLLOWED_AT, PROP_LIKED_AT, PROP_PURCHASED_AT,
    PROP_COMMENTED_AT, PROP_BOOKMARKED_AT, PROP_REACTION_TYPE, PROP_COMMENT_TEXT, PROP_SERVED,
    ensure_user_vertex_nql, ensure_post_vertex_nql,
};

// ── Golden-string safety net for the write_edge/delete_edge consolidation ──
// No cache is configured on these GraphClients, so vertex_bloom_check always
// returns (false, false) and every upsert clause is always emitted — the
// generated query is a pure deterministic function of the inputs below.
// These lock in the exact nGQL each write_* method produced BEFORE the
// write_edge/delete_edge helper existed; the refactor must keep them
// byte-identical.

const ADDR_A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ADDR_B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const POST_ID: &str = "post-uuid-1234";
const EVENT_ID: &str = "0xdeadbeef";

#[tokio::test]
async fn golden_write_follows_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_follows_edge(ADDR_A, ADDR_B, EVENT_ID).await;
    let expected = format!(
        "USE {space};\n{upsert_fwr}\n{upsert_fwe}\nINSERT EDGE IF NOT EXISTS {e_follows}({p_eid}, {p_followed_at}, {p_weight}) VALUES \"{fwr_vid}\" -> \"{fwe_vid}\":(\"{eid}\", now(), 1.0);",
        space = SPACE_THERAGRAPH,
        upsert_fwr = ensure_user_vertex_nql(&vid_user(ADDR_A), ADDR_A),
        upsert_fwe = ensure_user_vertex_nql(&vid_user(ADDR_B), ADDR_B),
        e_follows = EDGE_FOLLOWS,
        p_eid = PROP_EVENT_ID,
        p_followed_at = PROP_FOLLOWED_AT,
        p_weight = PROP_WEIGHT,
        fwr_vid = vid_user(ADDR_A),
        fwe_vid = vid_user(ADDR_B),
        eid = EVENT_ID,
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_delete_follows_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.delete_follows_edge(ADDR_A, ADDR_B).await;
    let expected = format!(
        "USE {space};\nDELETE EDGE {e_follows} \"{fwr_vid}\" -> \"{fwe_vid}\";",
        space = SPACE_THERAGRAPH,
        e_follows = EDGE_FOLLOWS,
        fwr_vid = vid_user(ADDR_A),
        fwe_vid = vid_user(ADDR_B),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_comments_on() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_comments_on(ADDR_A, POST_ID, EVENT_ID, "nice post").await;
    let rank = comment_rank(EVENT_ID);
    let expected = format!(
        "USE {space};\n{upsert_cmtr}\n{upsert_pid}\nINSERT EDGE {e_comments_on}({p_eid}, {p_comment_text}, {p_commented_at}) VALUES \"{cmtr_vid}\" -> \"{pid_vid}\"@{rank}:(\"{eid}\", \"{preview}\", now());",
        space = SPACE_THERAGRAPH,
        upsert_cmtr = ensure_user_vertex_nql(&vid_user(ADDR_A), ADDR_A),
        upsert_pid = ensure_post_vertex_nql(&vid_post(POST_ID), POST_ID),
        cmtr_vid = vid_user(ADDR_A),
        pid_vid = vid_post(POST_ID),
        e_comments_on = EDGE_COMMENTS_ON,
        rank = rank,
        eid = EVENT_ID,
        preview = "nice post",
        p_eid = PROP_EVENT_ID,
        p_comment_text = PROP_COMMENT_TEXT,
        p_commented_at = PROP_COMMENTED_AT,
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_likes_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_likes_edge(ADDR_A, POST_ID, EVENT_ID, "like").await;
    let weight = map_reaction_weight("like");
    let expected = format!(
        "USE {space};\n{upsert_lkr}\n{upsert_pid}\nINSERT EDGE IF NOT EXISTS {e_likes}({p_eid}, {p_liked_at}, {p_rt}, {p_weight}) VALUES \"{lkr_vid}\" -> \"{pid_vid}\":(\"{eid}\", now(), \"{rt}\", {wt});",
        space = SPACE_THERAGRAPH,
        upsert_lkr = ensure_user_vertex_nql(&vid_user(ADDR_A), ADDR_A),
        upsert_pid = ensure_post_vertex_nql(&vid_post(POST_ID), POST_ID),
        lkr_vid = vid_user(ADDR_A),
        pid_vid = vid_post(POST_ID),
        e_likes = EDGE_LIKES,
        eid = EVENT_ID,
        rt = "like",
        wt = weight,
        p_eid = PROP_EVENT_ID,
        p_liked_at = PROP_LIKED_AT,
        p_rt = PROP_REACTION_TYPE,
        p_weight = PROP_WEIGHT,
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_purchases_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_purchases_edge(ADDR_A, POST_ID, EVENT_ID).await;
    let expected = format!(
        "USE {space};\n{upsert_usr}\n{upsert_pid}\nINSERT EDGE {e_purchases}({p_eid}, {p_purchased_at}, {p_weight}) VALUES \"{buyer_vid}\" -> \"{pid_vid}\":(\"{eid}\", now(), 2.0);",
        space = SPACE_THERAGRAPH,
        upsert_usr = ensure_user_vertex_nql(&vid_user(ADDR_A), ADDR_A),
        upsert_pid = ensure_post_vertex_nql(&vid_post(POST_ID), POST_ID),
        buyer_vid = vid_user(ADDR_A),
        pid_vid = vid_post(POST_ID),
        e_purchases = EDGE_PURCHASES,
        eid = EVENT_ID,
        p_eid = PROP_EVENT_ID,
        p_purchased_at = PROP_PURCHASED_AT,
        p_weight = PROP_WEIGHT,
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_bookmark_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_bookmark_edge(ADDR_A, POST_ID, EVENT_ID).await;
    let expected = format!(
        "USE {space};\n{upsert_usr}\n{upsert_pid}\nINSERT EDGE IF NOT EXISTS {e_bm}({p_eid}, {p_bm_at}) VALUES \"{usr_vid}\" -> \"{pid_vid}\":(\"{eid}\", now());",
        space = SPACE_THERAGRAPH,
        upsert_usr = ensure_user_vertex_nql(&vid_user(ADDR_A), ADDR_A),
        upsert_pid = ensure_post_vertex_nql(&vid_post(POST_ID), POST_ID),
        usr_vid = vid_user(ADDR_A),
        pid_vid = vid_post(POST_ID),
        e_bm = EDGE_BOOKMARKED,
        p_eid = PROP_EVENT_ID,
        p_bm_at = PROP_BOOKMARKED_AT,
        eid = EVENT_ID,
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_delete_bookmark_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.delete_bookmark_edge(ADDR_A, POST_ID).await;
    let expected = format!(
        "USE {space};\nDELETE EDGE {e_bm} \"{usr_vid}\" -> \"{pid_vid}\";",
        space = SPACE_THERAGRAPH,
        e_bm = EDGE_BOOKMARKED,
        usr_vid = vid_user(ADDR_A),
        pid_vid = vid_post(POST_ID),
    );
    assert_eq!(transport.last_query(), expected);
}

// ── Regression tests: UPDATE EDGE ... WHEN must carry an explicit YIELD ──
// Nebula rejects `UPDATE EDGE ... WHEN <cond>;` with no YIELD clause as
// `SemanticError: Missing yield clause` — a real production failure that
// opened the write circuit breaker after 6-7 consecutive failures on
// every recommendation-serving write (write_recommended_to_batch is
// called on every feed request). The other two UPDATE-EDGE-WHEN call
// sites had the identical gap; they just hadn't been observed failing
// yet since they only fire on click/purchase, not every feed request.

#[tokio::test]
async fn write_recommended_to_batch_includes_yield_clause() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_recommended_to_batch(ADDR_A, &[(POST_ID.into(), 1.0)]).await.unwrap();
    let query = transport.last_query();
    assert!(query.contains("UPDATE EDGE"), "expected an UPDATE EDGE statement: {query}");
    assert!(
        query.contains(&format!("YIELD {EDGE_RECOMMENDED_TO}.{PROP_SERVED} AS served")),
        "UPDATE EDGE ... WHEN needs an explicit YIELD or Nebula rejects it: {query}"
    );
}

#[tokio::test]
async fn mark_recommendation_served_includes_yield_clause() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.mark_recommendation_served(ADDR_A, POST_ID).await;
    let query = transport.last_query();
    assert!(
        query.contains(&format!("YIELD {EDGE_RECOMMENDED_TO}.{PROP_SERVED} AS served")),
        "UPDATE EDGE ... WHEN needs an explicit YIELD or Nebula rejects it: {query}"
    );
}

#[tokio::test]
async fn mark_recommendations_served_batch_includes_yield_clause() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.mark_recommendations_served_batch(ADDR_A, &[POST_ID.to_owned()]).await;
    let query = transport.last_query();
    assert!(
        query.contains(&format!("YIELD {EDGE_RECOMMENDED_TO}.{PROP_SERVED} AS served")),
        "UPDATE EDGE ... WHEN needs an explicit YIELD or Nebula rejects it: {query}"
    );
}

// RS-09: circuit opens after CIRCUIT_OPEN_THRESHOLD consecutive failures.
#[tokio::test]
async fn circuit_opens_after_threshold_failures() {
    let gc = GraphClient::with_transport(FailingTransport::always_fail());
    for _ in 0..CIRCUIT_OPEN_THRESHOLD {
        let _ = gc.execute_query(&Stmt::constant("USE theragraph;")).await;
    }
    assert!(
        gc.read_cb.circuit_open.load(Ordering::Relaxed),
        "circuit should be open after {CIRCUIT_OPEN_THRESHOLD} failures"
    );
}

// RS-09: circuit stays closed when failures are below threshold.
#[tokio::test]
async fn circuit_stays_closed_below_threshold() {
    let gc = GraphClient::with_transport(FailingTransport::fail_then_recover(
        CIRCUIT_OPEN_THRESHOLD - 1,
    ));
    for _ in 0..(CIRCUIT_OPEN_THRESHOLD - 1) {
        let _ = gc.execute_query(&Stmt::constant("USE theragraph;")).await;
    }
    assert!(
        !gc.read_cb.circuit_open.load(Ordering::Relaxed),
        "circuit should still be closed below threshold"
    );
}

// RS-09: consecutive_failures resets to 0 after a successful call.
#[tokio::test]
async fn success_resets_consecutive_failures() {
    // fail THRESHOLD-1 times, then succeed
    let gc = GraphClient::with_transport(FailingTransport::fail_then_recover(
        CIRCUIT_OPEN_THRESHOLD - 1,
    ));
    for _ in 0..(CIRCUIT_OPEN_THRESHOLD - 1) {
        let _ = gc.execute_query(&Stmt::constant("USE theragraph;")).await;
    }
    // should succeed now
    let result = gc.execute_query(&Stmt::constant("USE theragraph;")).await;
    assert!(result.is_ok(), "expected success after recovery");
    assert_eq!(
        gc.read_cb.consecutive_failures.load(Ordering::Relaxed),
        0,
        "consecutive_failures should reset to 0 on success"
    );
}

// RS-09: open circuit returns Err immediately without hitting the transport.
#[tokio::test]
async fn open_circuit_returns_err_without_transport_call() {
    let transport = FailingTransport::always_fail();
    let gc = GraphClient::with_transport(transport);

    // Force circuit open
    for _ in 0..CIRCUIT_OPEN_THRESHOLD {
        let _ = gc.execute_query(&Stmt::constant("USE theragraph;")).await;
    }
    assert!(gc.read_cb.circuit_open.load(Ordering::Relaxed));

    // Force last_opened_at to the recent past so the 30-second cooldown blocks
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    gc.read_cb.last_opened_at.store(now, Ordering::Relaxed);

    let call_count_before = gc.read_cb.consecutive_failures.load(Ordering::Relaxed);
    let result = gc.execute_query(&Stmt::constant("USE theragraph;")).await;
    // Should bail early with circuit-open error, not increment failure counter
    assert!(result.is_err());
    // consecutive_failures should NOT change — transport was not called
    assert_eq!(
        gc.read_cb.consecutive_failures.load(Ordering::Relaxed),
        call_count_before,
        "open circuit should skip transport; consecutive_failures must not increment"
    );
}

// RS-09: parse_nebula_table handles __NULL__ scores without dropping the row.
#[test]
fn parse_nebula_table_handles_null_scores() {
    let output = "\
+--------+---------+\n\
| post_id | score  |\n\
+--------+---------+\n\
| \"nft1\" | 1.5    |\n\
| \"nft2\" | __NULL__ |\n\
| \"nft3\" | 0.8    |\n\
+--------+---------+\n\
";
    let results = parse_nebula_table(output, 1, 2);
    // nft1 and nft3 have numeric scores; nft2 is NULL → score 0.0
    let nft2 = results.iter().find(|(k, _)| k == "nft2");
    assert!(nft2.is_some(), "nft2 (__NULL__ score) should be present");
    assert_eq!(nft2.unwrap().1, 0.0, "NULL score should map to 0.0");
    assert_eq!(results.len(), 3, "all three rows should be parsed");
}

// ── cache_aside / prefixed preference reads (no Redis: the no-cache and failure paths) ──────────────────

mod cache_aside {
    use super::*;
    use super::super::test_support::CannedTransport;

    #[tokio::test]
    async fn without_a_cache_it_fetches_and_returns_the_fetched_value() {
        let gc = GraphClient::with_transport(CapturingTransport::new());
        let fetched = std::sync::atomic::AtomicU32::new(0);
        let got = gc
            .cache_aside(
                async |_cache| -> Option<u32> { panic!("no cache is configured: nothing to read") },
                |hit| hit,
                async || {
                    fetched.fetch_add(1, Ordering::Relaxed);
                    Ok(7u32)
                },
                async |_cache, _value| panic!("no cache is configured: nothing to write"),
            )
            .await
            .unwrap();
        assert_eq!((got, fetched.load(Ordering::Relaxed)), (7, 1));
    }

    #[tokio::test]
    async fn a_failed_fetch_is_returned_as_it_is() {
        let gc = GraphClient::with_transport(CapturingTransport::new());
        let err = gc
            .cache_aside(
                async |_cache| -> Option<u32> { None },
                |hit| hit,
                async || -> Result<u32> { anyhow::bail!("nebula is down") },
                async |_cache, _value| {},
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "nebula is down");
    }

    const TABLE: &str = "\
+----------------+------+\n\
| vid            | conf |\n\
+----------------+------+\n\
| \"style:late-night\" | 0.9  |\n\
| \"style:calm\"       | 0.4  |\n\
| \"genre:house\"      | 0.7  |\n\
+----------------+------+\n\
";

    /// The style and the genre read share one parse: only the rows with their own prefix survive, prefix stripped.
    #[tokio::test]
    async fn style_and_genre_reads_keep_only_their_own_prefix() {
        let (t, _log) = CannedTransport::new(TABLE);
        let gc = GraphClient::with_transport(t);
        let style = gc.get_style_preferences(ADDR_A).await.unwrap();
        let mut tags: Vec<&str> = style.keys().map(|k| k.as_ref()).collect();
        tags.sort_unstable();
        assert_eq!(tags, ["calm", "late-night"]);
        assert_eq!(style["late-night"], 0.9);
        let genre = gc.get_genre_preferences(ADDR_A).await.unwrap();
        assert_eq!(genre.keys().map(|k| k.as_ref()).collect::<Vec<&str>>(), ["house"]);
        assert_eq!(genre["house"], 0.7);
    }

    #[tokio::test]
    async fn a_bad_address_is_refused_before_anything_is_read() {
        let gc = GraphClient::with_transport(CapturingTransport::new());
        assert!(gc.get_style_preferences("nope").await.is_err());
        assert!(gc.get_genre_preferences("nope").await.is_err());
        assert!(gc.transport.queries.lock().unwrap().is_empty());
    }
}

// ── Declared favourite genres: read only "declared", replace on write ───────

mod declared_genres {
    use super::*;
    use crate::recommendation::graph_client::nql_read::declared_genre_slugs;
    use crate::recommendation::graph_client::nql::delete_declared_genres;
    use crate::recommendation::schema_consts::{GenreSlug, ValidAddr};
    use crate::recommendation::schema_consts::{EDGE_GENRE_PREFERENCE, PROP_CONFIDENCE, PROP_SIGNAL_SOURCE};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[test]
    fn declared_read_query_filters_on_source() {
        assert_eq!(
            declared_genre_slugs(&ValidAddr::strict("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap()),
            format!(
                "USE {space};\nGO FROM \"user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" OVER {e} WHERE {e}.{src} == \"declared\" \
                 YIELD dst(edge) AS genre_vid, {e}.{conf} AS conf | ORDER BY $-.conf DESC | LIMIT 50;",
                space = SPACE_THERAGRAPH, e = EDGE_GENRE_PREFERENCE, src = PROP_SIGNAL_SOURCE, conf = PROP_CONFIDENCE
            )
        );
    }

    fn slugs(v: &[&str]) -> Vec<GenreSlug> { v.iter().filter_map(|s| GenreSlug::sanitize(s)).collect() }

    #[test]
    fn delete_statement_some_removed() {
        let a = ValidAddr::strict(ADDR_A).unwrap();
        let got = delete_declared_genres(&a, &slugs(&["deep-house", "trance"])).remove(0);
        assert_eq!(
            got,
            format!(
                "USE {space};\nDELETE EDGE {e} \"user:{ADDR_A}\" -> \"genre:deep-house\", \"user:{ADDR_A}\" -> \"genre:trance\";",
                space = SPACE_THERAGRAPH, e = EDGE_GENRE_PREFERENCE
            )
        );
    }

    #[test]
    fn delete_statement_none_removed_is_no_statement() {
        assert!(delete_declared_genres(&ValidAddr::strict(ADDR_A).unwrap(), &[]).is_empty());
    }

    #[test]
    fn delete_statement_all_removed_names_every_edge() {
        let all: Vec<GenreSlug> = (0..30).filter_map(|i| GenreSlug::sanitize(&format!("g{i}"))).collect();
        let got = delete_declared_genres(&ValidAddr::strict(ADDR_A).unwrap(), &all);
        assert_eq!(got.iter().map(|q| q.matches("-> \"genre:").count()).sum::<usize>(), 30);
        assert!(got.iter().all(|q| q.ends_with(';')));
    }

    #[test]
    fn delete_statement_sanitises_slugs_like_the_upsert_and_skips_empties() {
        // A slug that sanitises to nothing never becomes a GenreSlug, so it cannot reach the statement.
        let got = delete_declared_genres(
            &ValidAddr::strict(ADDR_A).unwrap(),
            &slugs(&["Deep House\"; DROP", "!!!"]),
        )
        .remove(0);
        assert!(!got.contains("\"; DROP"), "{got}");
        assert_eq!(got.matches("-> \"genre:").count(), 1, "{got}");
        assert!(delete_declared_genres(&ValidAddr::strict(ADDR_A).unwrap(), &slugs(&["!!!"])).is_empty());
    }

    /// A tiny in-memory stand-in for the genre_preference edges of ONE user: understands exactly the three statements the genre code emits.
    struct FakeGenreGraph {
        edges: Mutex<BTreeMap<String, (String, f32)>>,
    }
    impl FakeGenreGraph {
        fn with(rows: &[(&str, &str)]) -> Self {
            Self { edges: Mutex::new(rows.iter().map(|(v, s)| (v.to_string(), (s.to_string(), 1.0))).collect()) }
        }
        fn vids_in(q: &str) -> Vec<String> {
            q.split("-> \"").skip(1).filter_map(|p| p.split('"').next()).map(str::to_string).collect()
        }
    }
    impl crate::recommendation::graph_transport::GraphTransport for FakeGenreGraph {
        fn execute(&self, q: &Stmt) -> impl std::future::Future<Output = anyhow::Result<String>> + Send {
            let mut edges = self.edges.lock().unwrap();
            let out = if q.contains("UPSERT EDGE ON") {
                let source = if q.contains("= \"declared\"") { "declared" } else { "companion" };
                for v in Self::vids_in(q) { edges.insert(v, (source.to_string(), 1.0)); }
                String::new()
            } else if q.contains("DELETE EDGE") {
                for v in Self::vids_in(q) { edges.remove(&v); }
                String::new()
            } else if q.contains("GO FROM") {
                let only_declared = q.contains("== \"declared\"");
                let mut s = String::from("+---+---+\n| genre_vid | conf |\n+---+---+\n");
                for (v, (src, c)) in edges.iter() {
                    if only_declared && src != "declared" { continue; }
                    s.push_str(&format!("| \"{v}\" | {c:.1} |\n"));
                }
                s
            } else { String::new() };
            async move { Ok(out) }
        }
    }

    fn strs(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[tokio::test]
    async fn replacing_drops_removed_declared_keeps_companion_and_reads_only_declared() {
        let gc = GraphClient::with_transport(FakeGenreGraph::with(&[("genre:a", "declared"), ("genre:b", "declared"), ("genre:c", "declared"), ("genre:7", "companion")]));
        gc.replace_declared_genre_edges(ADDR_A, &strs(&["a", "b"])).await;
        assert_eq!(gc.get_declared_genre_slugs(ADDR_A).await.unwrap(), strs(&["a", "b"]));
        // the companion edge is still there, and the recommender's own read still sees it
        let all = gc.get_genre_preferences(ADDR_A).await.unwrap();
        assert!(all.contains_key("7") && all.contains_key("a") && !all.contains_key("c"), "{all:?}");
    }

    #[tokio::test]
    async fn replacing_with_an_empty_list_removes_every_declared_edge_only() {
        let gc = GraphClient::with_transport(FakeGenreGraph::with(&[("genre:a", "declared"), ("genre:7", "companion")]));
        gc.replace_declared_genre_edges(ADDR_A, &[]).await;
        assert!(gc.get_declared_genre_slugs(ADDR_A).await.unwrap().is_empty());
        assert!(gc.get_genre_preferences(ADDR_A).await.unwrap().contains_key("7"));
    }

    #[tokio::test]
    async fn a_failed_read_deletes_nothing() {
        // The declared read fails (always-fail transport): no DELETE is attempted and nothing panics.
        let gc = GraphClient::with_transport(FailingTransport::always_fail());
        gc.replace_declared_genre_edges(ADDR_A, &strs(&["a"])).await;
        assert!(gc.get_declared_genre_slugs(ADDR_A).await.is_err());
    }
}

const COMPANION_USER: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[tokio::test]
async fn golden_companion_style_edge_time_context_unchanged() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_companion_preference_edges(COMPANION_USER, &["chill".to_string()], &[], 0.5, "night").await;
    let expected = format!(
        "USE {space};\n{upsert}UPSERT EDGE ON style_preference \"{usr}\" -> \"style:chill\" \
                 SET source = \"companion\", \
                     confidence = CASE WHEN updated_at IS NULL THEN 0.5000 \
                         ELSE confidence * 0.7 + 0.5000 * 0.3 END, \
                     time_context = \"night\", \
                     updated_at = now();",
        space = SPACE_THERAGRAPH,
        upsert = ensure_user_vertex_nql(&vid_user(COMPANION_USER), COMPANION_USER),
        usr = vid_user(COMPANION_USER),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn companion_empty_time_context_writes_anytime() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_companion_preference_edges(COMPANION_USER, &["chill".to_string()], &[], 0.5, "").await;
    assert!(transport.last_query().contains("time_context = \"anytime\""));
}

#[tokio::test]
async fn companion_hostile_time_context_emits_no_statement() {
    let long = "a".repeat(33);
    for bad in ["night\\", "ni\\ght", "ni\"ght", "night\n", "a;b", "x\"; DROP SPACE theragraph; --", "noite\u{e9}", long.as_str()] {
        let gc = GraphClient::with_transport(CapturingTransport::new());
        let transport = Arc::clone(&gc.transport);
        gc.write_companion_preference_edges(COMPANION_USER, &["chill".to_string()], &[3], 0.5, bad).await;
        assert!(transport.queries.lock().unwrap().is_empty(), "{bad:?} must emit nothing");
    }
}

// ── Stage-1 nGQL safety net: exact text of every statement shape the typed-builder
// migration touches (UPSERT-with-aggregate family + preference upserts). Literal
// text on purpose — these must stay green, byte for byte, across the migration.

fn golden_uv(addr: &str) -> String {
    format!(
        "INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES \"user:{addr}\":(\"{addr}\", \"\", 0, 0, 0, 0);"
    )
}

fn golden_pv(id: &str) -> String {
    format!(
        "INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES \"post:{id}\":(\"{id}\", \"\", \"\", 0, 0, \"\", \"\");"
    )
}

#[tokio::test]
async fn golden_write_view_event() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_view_event(ADDR_A, POST_ID, EVENT_ID, 30).await;
    let expected = format!(
        "USE theragraph;\n{}\n{}\nUPSERT EDGE ON view_event \"user:{ADDR_A}\" -> \"post:{POST_ID}\" SET event_id = \"{EVENT_ID}\", event_time = now(), duration_seconds = duration_seconds + 30;",
        golden_uv(ADDR_A), golden_pv(POST_ID),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_creator_affinity() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_creator_affinity(ADDR_A, ADDR_B, 30).await;
    let expected = format!(
        "USE theragraph;\n{}\n{}\nUPSERT EDGE ON creator_affinity \"user:{ADDR_A}\" -> \"user:{ADDR_B}\" SET total_views = total_views + 1, total_duration_secs = total_duration_secs + 30, affinity_score = 10.0 * (1.0 - exp(-(toFloat(total_duration_secs) / 1800.0))), last_interaction_at = now();",
        golden_uv(ADDR_A), golden_uv(ADDR_B),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_music_listen_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_music_listen_edge(ADDR_A, POST_ID, EVENT_ID, 45, 0.5).await;
    let expected = format!(
        "USE theragraph;\n{}\n{}\nUPSERT EDGE ON music_listen \"user:{ADDR_A}\" -> \"post:{POST_ID}\" SET event_id = \"{EVENT_ID}\", listened_at = now(), duration_seconds = duration_seconds + 45, pct_played = sqrt(pct_played * 0.5000), weight = 1.0;",
        golden_uv(ADDR_A), golden_pv(POST_ID),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_vid_watch_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_vid_watch_edge(ADDR_A, POST_ID, EVENT_ID, 60, 0.75).await;
    let expected = format!(
        "USE theragraph;\n{}\n{}\nUPSERT EDGE ON vid_watch \"user:{ADDR_A}\" -> \"post:{POST_ID}\" SET event_id = \"{EVENT_ID}\", watched_at = now(), duration_seconds = duration_seconds + 60, pct_played = sqrt(pct_played * 0.7500), rewatch_count = rewatch_count + 1, weight = 1.0;",
        golden_uv(ADDR_A), golden_pv(POST_ID),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_write_music_creator_affinity() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    // quality seconds = 100 * 0.5 = 50
    gc.write_music_creator_affinity(ADDR_A, ADDR_B, 100, 0.5).await;
    let expected = format!(
        "USE theragraph;\n{}\n{}\nUPSERT EDGE ON creator_affinity \"user:{ADDR_A}\" -> \"user:{ADDR_B}\" SET total_views = total_views + 1, total_duration_secs = total_duration_secs + 50, affinity_score = 10.0 * (1.0 - exp(-(toFloat(total_duration_secs) / 1800.0))), last_interaction_at = now();",
        golden_uv(ADDR_A), golden_uv(ADDR_B),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_companion_genre_edge() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_companion_preference_edges(ADDR_A, &[], &[7], 0.5, "night").await;
    let expected = format!(
        "USE theragraph;\n{}UPSERT EDGE ON genre_preference \"user:{ADDR_A}\" -> \"genre:7\" SET source = \"companion\", confidence = CASE WHEN updated_at IS NULL THEN 0.5000 ELSE confidence * 0.7 + 0.5000 * 0.3 END, updated_at = now();",
        golden_uv(ADDR_A),
    );
    assert_eq!(transport.last_query(), expected);
}

#[tokio::test]
async fn golden_declared_genre_edges() {
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let transport = Arc::clone(&gc.transport);
    gc.write_genre_preference_edges(ADDR_A, &["Deep House".to_string(), "!!!".to_string(), "techno".to_string()]).await;
    let q = transport.queries.lock().unwrap().clone();
    assert_eq!(q.len(), 2, "the all-punctuation slug is skipped");
    for (i, slug) in ["deep-house", "techno"].iter().enumerate() {
        let expected = format!(
            "USE theragraph;\n{}UPSERT EDGE ON genre_preference \"user:{ADDR_A}\" -> \"genre:{slug}\" SET source = \"declared\", confidence = CASE WHEN updated_at IS NULL THEN 1.0 ELSE confidence * 0.7 + 1.0 * 0.3 END, updated_at = now();",
            golden_uv(ADDR_A),
        );
        assert_eq!(q[i], expected);
    }
}

#[tokio::test]
async fn golden_vid_watch_takes_only_the_strict_post_id_its_producer_emits() {
    let nft = "550e8400-e29b-41d4-a716-446655440000";
    let event = format!("fw:{ADDR_A}:{nft}");
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let t = Arc::clone(&gc.transport);
    gc.write_vid_watch_edge(ADDR_A, nft, &event, 60, 0.75).await;
    {
        let q = t.queries.lock().unwrap();
        assert_eq!(q.len(), 1);
        assert!(q[0].contains(&format!("UPSERT EDGE ON vid_watch \"user:{ADDR_A}\" -> \"post:{nft}\"")), "{}", q[0]);
        assert!(q[0].contains(&format!("event_id = \"{event}\"")), "{}", q[0]);
    }
    // what the lenient rule used to let through: a ':' in the post id, and one past 59 chars
    let before = t.queries.lock().unwrap().len();
    gc.write_vid_watch_edge(ADDR_A, &format!("fw:{ADDR_A}:{nft}"), &event, 60, 0.75).await;
    gc.write_vid_watch_edge(ADDR_A, "post:abc", &event, 60, 0.75).await;
    gc.write_vid_watch_edge(ADDR_A, &"a".repeat(60), &event, 60, 0.75).await;
    assert_eq!(t.queries.lock().unwrap().len(), before, "a loose post id reached the graph");
}

#[tokio::test]
async fn golden_hostile_inputs_emit_nothing() {
    // Every writer on the migrated path drops (emits no statement for) a hostile address or id.
    let bad_post = "p\"; DROP SPACE theragraph; --";
    let bad_addr = "0xAAAA\"; DROP";
    let gc = GraphClient::with_transport(CapturingTransport::new());
    let t = Arc::clone(&gc.transport);
    gc.write_view_event(bad_addr, POST_ID, EVENT_ID, 30).await;
    gc.write_view_event(ADDR_A, bad_post, EVENT_ID, 30).await;
    gc.write_view_event(ADDR_A, POST_ID, bad_post, 30).await;
    gc.write_creator_affinity(bad_addr, ADDR_B, 30).await;
    gc.write_creator_affinity(ADDR_A, bad_addr, 30).await;
    gc.write_music_listen_edge(ADDR_A, bad_post, EVENT_ID, 30, 0.5).await;
    gc.write_music_listen_edge(bad_addr, POST_ID, EVENT_ID, 30, 0.5).await;
    gc.write_vid_watch_edge(ADDR_A, bad_post, EVENT_ID, 30, 0.5).await;
    gc.write_vid_watch_edge(bad_addr, POST_ID, EVENT_ID, 30, 0.5).await;
    gc.write_music_creator_affinity(bad_addr, ADDR_B, 30, 0.5).await;
    gc.write_companion_preference_edges(bad_addr, &[], &[1], 0.5, "night").await;
    gc.write_genre_preference_edges(bad_addr, &["techno".to_string()]).await;
    assert!(t.queries.lock().unwrap().is_empty(), "{:?}", t.queries.lock().unwrap());
}

/// NebulaGraph answers an UPDATE of an absent edge with an error. For the served flag that is an
/// ordinary "never recommended to this person", so it must not open the write breaker.
#[tokio::test]
async fn marking_an_absent_edge_served_does_not_open_the_write_breaker() {
    struct Answers(&'static str);
    impl GraphTransport for Answers {
        fn execute(&self, _q: &Stmt) -> impl std::future::Future<Output = Result<String>> + Send {
            let msg = self.0;
            async move { anyhow::bail!("Nebula query error: {msg}") }
        }
    }
    for (answer, opens) in [("[ERROR (-1005)]: Storage Error: Vertex or edge not found.", false), ("[ERROR (-1005)]: Storage Error: RPC failure", true)] {
        let gc = GraphClient::with_transport(Answers(answer));
        for _ in 0..4 {
            gc.mark_recommendation_served(ADDR_A, POST_ID).await;
        }
        assert_eq!(gc.write_cb.is_open(), opens, "{answer}");
    }
}
