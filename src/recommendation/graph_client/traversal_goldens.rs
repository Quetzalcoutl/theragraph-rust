//! Stage-2 safety net: the EXACT nGQL text of every `traversal.rs` read and
//! recommended_to write, captured from the pre-migration code. Literal on
//! purpose; the typed read builders must reproduce these byte for byte.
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
async fn golden_read_fof_like() {
    let gc = client();
    let _ = gc.get_fof_recommendations(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows
  YIELD dst(edge) AS f_vid
  ORDER BY follows.weight DESC
  LIMIT 500
| GO 1 STEPS FROM $-.f_vid OVER follows
  YIELD $-.f_vid AS f_vid, dst(edge) AS fof_vid
  LIMIT 5000
| GROUP BY $-.fof_vid
  YIELD $-.fof_vid AS fof_vid,
        count(DISTINCT $-.f_vid) AS friend_count
| ORDER BY friend_count DESC
  LIMIT 1000
| GO 1 STEPS FROM $-.fof_vid OVER likes
  WHERE likes.reaction_type != "purchase"
  YIELD $-.fof_vid AS fof_vid, $-.friend_count AS friend_count,
        dst(edge) AS n_vid, likes.weight AS w, likes.liked_at AS liked_at
  LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        (count(DISTINCT $-.fof_vid) * 2.0 + sum($-.friend_count) * 1.5)
            * avg($-.w)
            * CASE WHEN max($-.liked_at) IS NULL OR max($-.liked_at) > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - max($-.liked_at)) / 86400.0 / 7.0)
               END AS score
| ORDER BY score DESC LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_fof_view() {
    let gc = client();
    let _ = gc.get_view_event_fof_recommendations(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows
  YIELD dst(edge) AS f_vid
  ORDER BY follows.weight DESC
  LIMIT 500
| GO 1 STEPS FROM $-.f_vid OVER view_event
  WHERE view_event.duration_seconds > 5
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        view_event.duration_seconds AS dur_secs,
        view_event.event_time AS etime
  LIMIT 10000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.f_vid) AS friend_count,
        sum(toFloat($-.dur_secs)) AS total_dwell,
        max($-.etime) AS most_recent_view
| YIELD $-.post_id AS post_id,
        $-.friend_count * ($-.total_dwell / 60.0)
            * CASE WHEN $-.most_recent_view IS NULL OR $-.most_recent_view > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent_view) / 86400.0 / 3.0)
               END AS score
| ORDER BY score DESC LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn viewer_suggestions_read_only_viewer_rooted_signals_and_empty_graph_is_empty() {
    let gc = client();
    let out = gc.get_viewer_suggestions(A, Some(B), 10).await.unwrap();
    assert!(out.is_empty(), "a graph with no edges must give no suggestions");
    let q = sent(&gc);
    assert_eq!(q.len(), 8, "follows_of + 6 viewer signals + audience");
    assert!(q[0].contains("OVER follows\n  YIELD dst(edge) AS fid\n  LIMIT 2000;"));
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
async fn golden_read_fof_comment() {
    let gc = client();
    let _ = gc.get_comment_fof_recommendations(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows
  YIELD dst(edge) AS f_vid
  LIMIT 200
| GO 1 STEPS FROM $-.f_vid OVER comments_on
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        comments_on.commented_at AS commented_at
  LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.f_vid) AS friend_count,
        count($-.f_vid) AS interaction_count,
        max($-.commented_at) AS most_recent
| YIELD $-.post_id AS post_id,
        toFloat($-.interaction_count) * toFloat($-.friend_count)
            * CASE WHEN $-.most_recent IS NULL OR $-.most_recent > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent) / 86400.0 / 14)
               END AS score
| ORDER BY score DESC LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_fof_purchase() {
    let gc = client();
    let _ = gc.get_purchase_fof_recommendations(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows
  YIELD dst(edge) AS f_vid
  LIMIT 200
| GO 1 STEPS FROM $-.f_vid OVER purchases
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        purchases.purchased_at AS purchased_at
  LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.f_vid) AS friend_count,
        max($-.purchased_at) AS most_recent
| YIELD $-.post_id AS post_id,
        toFloat($-.friend_count) * 3
            * CASE WHEN $-.most_recent IS NULL OR $-.most_recent > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent) / 86400.0 / 30)
               END AS score
| ORDER BY score DESC LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_fof_shared() {
    let gc = client();
    let _ = gc.get_shared_fof_recommendations(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows
  YIELD dst(edge) AS f_vid
  LIMIT 200
| GO 1 STEPS FROM $-.f_vid OVER shared
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        shared.shared_at AS shared_at
  LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.f_vid) AS friend_count,
        max($-.shared_at) AS most_recent
| YIELD $-.post_id AS post_id,
        toFloat($-.friend_count) * 1.5
            * CASE WHEN $-.most_recent IS NULL OR $-.most_recent > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent) / 86400.0 / 15)
               END AS score
| ORDER BY score DESC LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_fof_bookmark() {
    let gc = client();
    let _ = gc.get_bookmark_fof_recommendations(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows
  YIELD dst(edge) AS f_vid
  LIMIT 200
| GO 1 STEPS FROM $-.f_vid OVER bookmarked
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        bookmarked.bookmarked_at AS bookmarked_at
  LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.f_vid) AS friend_count,
        max($-.bookmarked_at) AS most_recent
| YIELD $-.post_id AS post_id,
        toFloat($-.friend_count) * 1.2
            * CASE WHEN $-.most_recent IS NULL OR $-.most_recent > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent) / 86400.0 / 10)
               END AS score
| ORDER BY score DESC LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_fof_vidwatch() {
    let gc = client();
    let _ = gc.get_vid_watch_fof_recommendations(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows
  YIELD dst(edge) AS f_vid
  LIMIT 200
| GO 1 STEPS FROM $-.f_vid OVER vid_watch
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        vid_watch.watched_at AS watched_at
  LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.f_vid) AS friend_count,
        max($-.watched_at) AS most_recent
| YIELD $-.post_id AS post_id,
        toFloat($-.friend_count) * 2
            * CASE WHEN $-.most_recent IS NULL OR $-.most_recent > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent) / 86400.0 / 14)
               END AS score
| ORDER BY score DESC LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_style() {
    let gc = client();
    let _ = gc.get_style_preferences(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER style_preference
  YIELD dst(edge) AS tag_vid, style_preference.confidence AS conf
| ORDER BY conf DESC
  LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_genre() {
    let gc = client();
    let _ = gc.get_genre_preferences(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER genre_preference
  YIELD dst(edge) AS genre_vid, genre_preference.confidence AS conf
| ORDER BY conf DESC
  LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_declared() {
    let gc = client();
    let _ = gc.get_declared_genre_slugs(A).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER genre_preference WHERE genre_preference.source == "declared" YIELD dst(edge) AS genre_vid, genre_preference.confidence AS conf
| ORDER BY conf DESC
  LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_read_style_mixed() {
    let gc = client();
    let _ = gc.get_style_preferences("0xAAAAaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
GO FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER style_preference
  YIELD dst(edge) AS tag_vid, style_preference.confidence AS conf
| ORDER BY conf DESC
  LIMIT 50;"####
    ]);
}

#[tokio::test]
async fn golden_write_rec_batch() {
    let gc = client();
    gc.write_recommended_to_batch(A, &[("p1".into(), 3.0), ("p2".into(), 1.0)]).await.unwrap();
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa":("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "", 0, 0, 0, 0);
INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES "post:p1":("p1", "", "", 0, 0, "", "");
INSERT EDGE IF NOT EXISTS recommended_to(score, served, computed_at) VALUES "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p1"@0:(1, false, now());
UPDATE EDGE ON recommended_to "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p1"@0 SET score = 1, computed_at = now() WHEN recommended_to.served == false YIELD recommended_to.served AS served;
INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES "post:p2":("p2", "", "", 0, 0, "", "");
INSERT EDGE IF NOT EXISTS recommended_to(score, served, computed_at) VALUES "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p2"@0:(0, false, now());
UPDATE EDGE ON recommended_to "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p2"@0 SET score = 0, computed_at = now() WHEN recommended_to.served == false YIELD recommended_to.served AS served;
"####
    ]);
}

#[tokio::test]
async fn golden_write_rec_multi() {
    let gc = client();
    gc.write_recommended_to_batch_multi(&[(A.to_string(), vec![("p1".into(), 3.0f32), ("p2".into(), 1.0)].into_boxed_slice()), (B.to_string(), vec![("p3".into(), 2.0f32)].into_boxed_slice())]).await.unwrap();
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa":("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "", 0, 0, 0, 0);
INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES "post:p1":("p1", "", "", 0, 0, "", "");
INSERT EDGE IF NOT EXISTS recommended_to(score, served, computed_at) VALUES "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p1"@0:(1, false, now());
UPDATE EDGE ON recommended_to "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p1"@0 SET score = 1, computed_at = now() WHEN recommended_to.served == false YIELD recommended_to.served AS served;
INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES "post:p2":("p2", "", "", 0, 0, "", "");
INSERT EDGE IF NOT EXISTS recommended_to(score, served, computed_at) VALUES "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p2"@0:(0, false, now());
UPDATE EDGE ON recommended_to "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p2"@0 SET score = 0, computed_at = now() WHEN recommended_to.served == false YIELD recommended_to.served AS served;
INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES "user:0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb":("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "", 0, 0, 0, 0);
INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES "post:p3":("p3", "", "", 0, 0, "", "");
INSERT EDGE IF NOT EXISTS recommended_to(score, served, computed_at) VALUES "user:0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" -> "post:p3"@0:(1, false, now());
UPDATE EDGE ON recommended_to "user:0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" -> "post:p3"@0 SET score = 1, computed_at = now() WHEN recommended_to.served == false YIELD recommended_to.served AS served;
"####
    ]);
}

#[tokio::test]
async fn golden_write_served() {
    let gc = client();
    gc.mark_recommendation_served(A, "p1").await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
UPDATE EDGE ON recommended_to "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p1"@0
SET served = true,
    computed_at = now()
WHEN recommended_to.served == false
YIELD recommended_to.served AS served;"####
    ]);
}

#[tokio::test]
async fn golden_write_served_batch() {
    let gc = client();
    gc.mark_recommendations_served_batch(A, &["p1".to_string(), "p2".to_string()]).await;
    assert_eq!(sent(&gc), vec![
        r####"USE theragraph;
UPDATE EDGE ON recommended_to "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p1"@0 SET served = true, computed_at = now() WHEN recommended_to.served == false YIELD recommended_to.served AS served;
UPDATE EDGE ON recommended_to "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" -> "post:p2"@0 SET served = true, computed_at = now() WHEN recommended_to.served == false YIELD recommended_to.served AS served;
"####
    ]);
}

#[tokio::test]
async fn golden_hostile_reads_reach_no_transport() {
    let gc = client();
    let bad = "0xAAAA\"; DROP";
    assert!(gc.get_fof_recommendations(bad).await.is_err());
    assert!(gc.get_view_event_fof_recommendations(bad).await.is_err());
    assert!(gc.get_viewer_suggestions(A, Some(bad), 5).await.is_err());
    assert!(gc.get_comment_fof_recommendations(bad).await.is_err());
    assert!(gc.get_style_preferences(bad).await.is_err());
    assert!(gc.get_genre_preferences(bad).await.is_err());
    assert!(gc.get_declared_genre_slugs(bad).await.is_err());
    gc.write_recommended_to_batch(bad, &[("p1".into(), 1.0)]).await.unwrap();
    gc.mark_recommendation_served(A, "p\"; DROP").await;
    gc.mark_recommendations_served_batch(bad, &["p1".to_string()]).await;
    assert!(sent(&gc).is_empty());
}
