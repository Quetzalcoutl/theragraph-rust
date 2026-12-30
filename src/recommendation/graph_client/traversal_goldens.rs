//! Stage-2 safety net: the EXACT nGQL text of every `traversal.rs` read, one statement per line. Literal on
//! purpose; the typed read builders must reproduce these byte for byte. That a real NebulaGraph
//! accepts them is checked by `live_tests` (ignored by default: it needs a server).
//! `A`/`B` are lowercase; `*_mixed` pins that a checksummed address is lowercased.

use super::*;
use super::test_support::CapturingTransport;

const A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn client() -> GraphClient<CapturingTransport> {
    GraphClient::with_transport(CapturingTransport::new())
}

fn sent(gc: &GraphClient<CapturingTransport>) -> Vec<String> {
    gc.transport.queries.lock().unwrap().clone()
}

#[tokio::test]
async fn golden_read_friend_actions() {
    let gc = client();
    let _ = gc.refresh_friend_scores(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows YIELD dst(edge) AS friend, follows.weight AS closeness | ORDER BY $-.closeness DESC | LIMIT 200 | GO 1 STEPS FROM $-.friend OVER purchases, shared, likes, bookmarked, vid_watch, music_listen, comments_on, view_event WHERE (type(edge) != "likes" OR properties(edge).reaction_type != "purchase") AND (type(edge) != "view_event" OR properties(edge).duration_seconds > 5) YIELD $-.friend AS friend, dst(edge) AS work, type(edge) AS kind, coalesce(properties(edge).purchased_at, properties(edge).shared_at, properties(edge).liked_at, properties(edge).bookmarked_at, properties(edge).watched_at, properties(edge).listened_at, properties(edge).commented_at, properties(edge).event_time) AS at, properties(edge).duration_seconds AS secs | ORDER BY $-.at DESC | LIMIT 2000;"####
    ]);
}

#[tokio::test]
async fn viewer_suggestions_read_only_viewer_rooted_signals_and_empty_graph_is_empty() {
    let gc = client();
    let out = gc.get_viewer_suggestions(A, Some(B), 10).await.unwrap();
    assert!(out.is_empty(), "a graph with no edges must give no suggestions");
    let q = sent(&gc);
    assert_eq!(q.len(), 8, "follows_of + 6 viewer signals + audience");
    assert!(q[0].contains("OVER follows YIELD dst(edge) AS fid | LIMIT 2000;"));
    // every viewer signal is rooted at the viewer; only the audience boost starts at the creator
    let rooted_at_viewer = q.iter().filter(|s| s.contains("FROM \"user:0xaaaa")).count();
    let rooted_at_creator = q.iter().filter(|s| s.contains("FROM \"user:0xbbbb")).count();
    assert_eq!((rooted_at_viewer, rooted_at_creator), (7, 1));
    // no creator => no audience query
    let gc = client();
    let _ = gc.get_viewer_suggestions(A, None, 10).await.unwrap();
    assert_eq!(sent(&gc).len(), 7);
}

#[tokio::test]
async fn golden_read_style() {
    let gc = client();
    let _ = gc.get_style_preferences(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER style_preference YIELD dst(edge) AS tag_vid, style_preference.confidence AS conf | ORDER BY $-.conf DESC | LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_genre() {
    let gc = client();
    let _ = gc.get_genre_preferences(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER genre_preference YIELD dst(edge) AS genre_vid, genre_preference.confidence AS conf | ORDER BY $-.conf DESC | LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_declared() {
    let gc = client();
    let _ = gc.get_declared_genre_slugs(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER genre_preference WHERE genre_preference.source == "declared" YIELD dst(edge) AS genre_vid, genre_preference.confidence AS conf | ORDER BY $-.conf DESC | LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_style_mixed() {
    let gc = client();
    let _ = gc.get_style_preferences("0xAAAAaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER style_preference YIELD dst(edge) AS tag_vid, style_preference.confidence AS conf | ORDER BY $-.conf DESC | LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_hostile_reads_reach_no_transport() {
    let gc = client();
    let bad = "0xAAAA\"; DROP";
    assert!(gc.refresh_friend_scores(bad).await.is_err());
    assert!(gc.get_viewer_suggestions(A, Some(bad), 5).await.is_err());
    assert!(gc.get_style_preferences(bad).await.is_err());
    assert!(gc.get_genre_preferences(bad).await.is_err());
    assert!(gc.get_declared_genre_slugs(bad).await.is_err());
    assert!(sent(&gc).is_empty());
}
