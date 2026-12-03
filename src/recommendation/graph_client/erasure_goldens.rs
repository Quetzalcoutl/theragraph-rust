//! Exact statement text of the erasure builders.
use super::*;
use crate::recommendation::graph_client::{nql, nql_read::{self, TasteEdge}};
use crate::recommendation::graph_dlq::DLQ_STORED_CHARS;
use crate::recommendation::schema_consts::{EdgeKey, GraphVid, ValidAddr};

const ADDR_A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn user() -> ValidAddr { ValidAddr::strict(ADDR_A).unwrap() }

#[test]
fn golden_companion_style_read() {
    assert_eq!(
        nql_read::taste_edges(TasteEdge::Style, &user()),
        format!(
            "USE theragraph;\nGO FROM \"user:{ADDR_A}\" OVER style_preference \
             YIELD src(edge) AS src, dst(edge) AS dst, rank(edge) AS rank;"
        )
    );
}

#[test]
fn golden_companion_genre_read_filters_on_source_companion() {
    assert_eq!(
        nql_read::taste_edges(TasteEdge::CompanionGenre, &user()),
        format!(
            "USE theragraph;\nGO FROM \"user:{ADDR_A}\" OVER genre_preference \
             WHERE genre_preference.source == \"companion\" \
             YIELD src(edge) AS src, dst(edge) AS dst, rank(edge) AS rank;"
        )
    );
}

fn key(dst: &str, rank: i64) -> EdgeKey {
    EdgeKey { src: GraphVid::parse(&format!("user:{ADDR_A}")).unwrap(), dst: GraphVid::parse(dst).unwrap(), rank }
}

#[test]
fn golden_delete_short_list_is_one_statement() {
    let got = nql::delete_taste_edges(TasteEdge::Style, &[key("style:chill", 0), key("style:night", 0)]);
    assert_eq!(
        got,
        vec![format!(
            "USE theragraph;\nDELETE EDGE style_preference \"user:{ADDR_A}\" -> \"style:chill\" @ 0, \"user:{ADDR_A}\" -> \"style:night\" @ 0;"
        )]
    );
    let got = nql::delete_taste_edges(TasteEdge::CompanionGenre, &[key("genre:7", 0)]);
    assert_eq!(got, vec![format!("USE theragraph;\nDELETE EDGE genre_preference \"user:{ADDR_A}\" -> \"genre:7\" @ 0;")]);
    assert!(nql::delete_taste_edges(TasteEdge::Style, &[]).is_empty());
    // replayable from the DLQ, like every other write
    assert!(Stmt::from_dlq_row(got[0].as_str()).is_ok());
}

#[test]
fn golden_delete_long_list_is_chunked_under_the_dlq_limit_and_loses_no_edge() {
    let rows: Vec<EdgeKey> = (0..900).map(|i| key(&format!("style:tag-{i}"), 0)).collect();
    let got = nql::delete_taste_edges(TasteEdge::Style, &rows);
    assert!(got.len() > 1, "{} statements", got.len());
    for q in &got {
        assert!(q.len() <= DLQ_STORED_CHARS, "{} chars", q.len());
        assert!(q.starts_with("USE theragraph;\nDELETE EDGE style_preference \"user:"));
        assert!(q.ends_with(';'));
        assert!(Stmt::from_dlq_row(q.as_str()).is_ok());
    }
    let named: usize = got.iter().map(|q| q.matches(" -> \"style:tag-").count()).sum();
    assert_eq!(named, 900);
}

#[test]
fn golden_forget_user() {
    assert_eq!(nql::forget_user(&user()), format!("USE theragraph;\nDELETE VERTEX \"user:{ADDR_A}\" WITH EDGE;"));
}

