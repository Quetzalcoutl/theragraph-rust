//! Erasure behaviour against a stand-in graph: what is deleted, what survives, what is refused.
use super::*;
use super::test_support::FailingTransport;
use crate::recommendation::graph_transport::LINE_MAX_CHARS;


const ADDR_A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ADDR_B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

use std::collections::BTreeSet;
use std::sync::Mutex;

/// A stand-in graph: edges are (edge type, src, dst, source); understands exactly the statements the erasure code emits.
struct FakeTasteGraph {
    edges: Mutex<BTreeSet<(String, String, String, String)>>,
    vertices: Mutex<BTreeSet<String>>,
    log: Mutex<Vec<String>>,
    /// raw table rows appended to every GO answer (hostile rows)
    extra_rows: Vec<String>,
}
impl FakeTasteGraph {
    fn new(edges: &[(&str, &str, &str, &str)]) -> Self {
        Self {
            edges: Mutex::new(edges.iter().map(|(e, s, d, o)| (e.to_string(), s.to_string(), d.to_string(), o.to_string())).collect()),
            vertices: Mutex::new(BTreeSet::new()),
            log: Mutex::new(Vec::new()),
            extra_rows: Vec::new(),
        }
    }
    fn has(&self, edge: &str, src: &str, dst: &str) -> bool {
        self.edges.lock().unwrap().iter().any(|(e, s, d, _)| e == edge && s == src && d == dst)
    }
    fn count(&self) -> usize { self.edges.lock().unwrap().len() }
}
fn quoted(q: &str) -> Vec<String> {
    q.split('"').enumerate().filter(|(i, _)| i % 2 == 1).map(|(_, s)| s.to_string()).collect()
}
impl crate::recommendation::graph_transport::GraphTransport for std::sync::Arc<FakeTasteGraph> {
    fn execute(&self, q: &Stmt) -> impl std::future::Future<Output = anyhow::Result<String>> + Send {
        self.log.lock().unwrap().push(q.to_string());
        let mut edges = self.edges.lock().unwrap();
        let out = if q.contains("GO FROM") {
            let vid = quoted(q).remove(0);
            let edge = if q.contains("OVER style_preference") { "style_preference" } else { "genre_preference" };
            let only_companion = q.contains("source == \"companion\"");
            let mut s = String::from("+---+---+---+\n| src | dst | rank |\n+---+---+---+\n");
            for (e, src, dst, source) in edges.iter() {
                if e == edge && *src == vid && (!only_companion || source == "companion") {
                    s.push_str(&format!("| \"{src}\" | \"{dst}\" | 0 |\n"));
                }
            }
            for r in &self.extra_rows { s.push_str(r); s.push('\n'); }
            s
        } else if q.contains("DELETE EDGE") {
            let edge = if q.contains("DELETE EDGE style_preference") { "style_preference" } else { "genre_preference" };
            let v = quoted(q);
            for pair in v.chunks(2) {
                edges.retain(|(e, s, d, _)| !(e == edge && *s == pair[0] && *d == pair[1]));
            }
            String::new()
        } else if q.contains("DELETE VERTEX") {
            let vid = quoted(q).remove(0);
            edges.retain(|(_, s, d, _)| *s != vid && *d != vid);
            self.vertices.lock().unwrap().remove(&vid);
            String::new()
        } else { String::new() };
        async move { Ok(out) }
    }
}

fn u(a: &str) -> String { format!("user:{a}") }

fn graph() -> std::sync::Arc<FakeTasteGraph> {
    let (a, b) = (u(ADDR_A), u(ADDR_B));
    let g = FakeTasteGraph::new(&[
        ("style_preference", &a, "style:chill", "companion"),
        ("style_preference", &a, "style:café", "companion"),
        ("genre_preference", &a, "genre:7", "companion"),
        ("genre_preference", &a, "genre:deep-house", "declared"),
        ("genre_preference", &b, "genre:7", "companion"),
        ("style_preference", &b, "style:chill", "companion"),
        ("follows", &a, &b, ""),
    ]);
    std::sync::Arc::new(g)
}
fn deletes(g: &FakeTasteGraph) -> Vec<String> {
    g.log.lock().unwrap().iter().filter(|q| q.contains("DELETE")).cloned().collect()
}

#[tokio::test]
async fn companion_erase_removes_companion_taste_and_nothing_else() {
    let g = graph();
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    let n = gc.erase_companion_taste(ADDR_A).await.unwrap();
    assert_eq!(n, 3);
    let a = u(ADDR_A);
    assert!(!g.has("style_preference", &a, "style:chill"));
    assert!(!g.has("style_preference", &a, "style:café"), "a non-ASCII style tag must be erased too");
    assert!(!g.has("genre_preference", &a, "genre:7"));
    // survivors: the DECLARED genre, the follow, and everything of the other user
    assert!(g.has("genre_preference", &a, "genre:deep-house"));
    assert!(g.has("follows", &a, &u(ADDR_B)));
    assert!(g.has("genre_preference", &u(ADDR_B), "genre:7") && g.has("style_preference", &u(ADDR_B), "style:chill"));
    assert_eq!(g.count(), 4);
    // never a vertex delete
    assert!(deletes(&g).iter().all(|q| q.contains("DELETE EDGE")), "{:?}", deletes(&g));
}

#[tokio::test]
async fn companion_erase_twice_is_ok_with_zero_and_emits_no_delete() {
    let g = graph();
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    gc.erase_companion_taste(ADDR_A).await.unwrap();
    let before = deletes(&g).len();
    assert_eq!(gc.erase_companion_taste(ADDR_A).await.unwrap(), 0);
    assert_eq!(deletes(&g).len(), before);
}

#[tokio::test]
async fn companion_erase_normalises_a_checksummed_address() {
    let g = graph();
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    let upper = format!("0x{}", ADDR_A[2..].to_uppercase());
    assert_eq!(gc.erase_companion_taste(&upper).await.unwrap(), 3);
}

#[tokio::test]
async fn companion_erase_with_an_invalid_address_emits_nothing() {
    let g = graph();
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    for bad in ["", "0xabc", "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"", "x\"; DROP SPACE theragraph; --"] {
        assert!(gc.erase_companion_taste(bad).await.is_err(), "{bad}");
    }
    assert!(g.log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn companion_erase_refuses_hostile_rows_and_foreign_sources_and_deletes_nothing() {
    let mut g = FakeTasteGraph::new(&[("style_preference", &u(ADDR_A), "style:chill", "companion")]);
    g.extra_rows = vec![
        // someone else's edge, a quote, a semicolon, an unknown prefix, a non-vid, a short row
        format!("| \"{}\" | \"style:other\" | 0 |", u(ADDR_B)),
        format!("| \"{}\" | \"style:x\\\"; DROP\" | 0 |", u(ADDR_A)),
        format!("| \"{}\" | \"style:a;b\" | 0 |", u(ADDR_A)),
        format!("| \"{}\" | \"post:p1\" | 0 |", u(ADDR_A)),
        format!("| \"{}\" | \"evil:1\" | 0 |", u(ADDR_A)),
        format!("| {} | \"style:bare\" | 0 |", u(ADDR_A)),
        "| garbage |".to_string(),
    ];
    let g = std::sync::Arc::new(g);
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    // a read with rows the parser refused is not a trustworthy read: an error (the handler answers 503),
    // never "deleted 1", and not one delete statement: the good row waits for the retry
    let err = gc.erase_companion_taste(ADDR_A).await.unwrap_err().to_string();
    assert!(err.contains("unexpected shape"), "{err}");
    let d = deletes(&g);
    assert!(d.is_empty(), "{d:?}");
    assert!(g.has("style_preference", &u(ADDR_A), "style:chill"));
}

#[tokio::test]
async fn companion_erase_on_an_unreachable_graph_is_an_error_not_success() {
    let gc = GraphClient::with_transport(FailingTransport::always_fail());
    assert!(gc.erase_companion_taste(ADDR_A).await.is_err());
}

#[tokio::test]
async fn companion_erase_splits_a_long_list_into_statements_each_under_the_limit() {
    let a = u(ADDR_A);
    let owned: Vec<(String, String)> = (0..700).map(|i| (a.clone(), format!("style:t-{i}"))).collect();
    let rows: Vec<(&str, &str, &str, &str)> = owned.iter().map(|(s, d)| ("style_preference", s.as_str(), d.as_str(), "companion")).collect();
    let g = std::sync::Arc::new(FakeTasteGraph::new(&rows));
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    assert_eq!(gc.erase_companion_taste(ADDR_A).await.unwrap(), 700);
    let d = deletes(&g);
    assert!(d.len() > 1);
    assert!(d.iter().all(|q| q.len() <= LINE_MAX_CHARS));
    assert_eq!(g.count(), 0);
}

#[tokio::test]
async fn forget_user_emits_exactly_one_delete_vertex_for_the_right_vid() {
    let g = graph();
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    gc.forget_user_vertex(ADDR_A).await.unwrap();
    let d = deletes(&g);
    assert_eq!(d, vec![format!("USE theragraph;\nDELETE VERTEX \"user:{ADDR_A}\" WITH EDGE;")]);
    // all of A's edges in both directions are gone (the stand-in removes what the statement names); B's own taste edges stay
    assert!(!g.has("follows", &u(ADDR_A), &u(ADDR_B)));
    assert!(g.has("genre_preference", &u(ADDR_B), "genre:7"));
    // idempotent
    gc.forget_user_vertex(ADDR_A).await.unwrap();
    assert_eq!(deletes(&g).len(), 2);
}

#[tokio::test]
async fn forget_user_rejects_bad_addresses_and_reports_an_unreachable_graph() {
    let g = graph();
    let gc = GraphClient::with_transport(std::sync::Arc::clone(&g));
    for bad in ["", "0xabc", "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\""] {
        assert!(gc.forget_user_vertex(bad).await.is_err(), "{bad}");
    }
    assert!(g.log.lock().unwrap().is_empty());
    let down = GraphClient::with_transport(FailingTransport::always_fail());
    assert!(down.forget_user_vertex(ADDR_A).await.is_err());
}
