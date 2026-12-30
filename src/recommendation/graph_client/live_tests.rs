//! Runs the graph statements against a REAL NebulaGraph and checks what they answer, not just
//! their text. The goldens pin the text; only a server can say whether the text is valid.
//!
//! Ignored by default. It writes made-up people and works, so point it only at a throwaway graph
//! that has the `theragraph` schema loaded:
//!
//! ```text
//! NEBULA_LIVE_TEST_PORT=29669 cargo test --lib live_tests -- --ignored
//! ```

use super::*;
use crate::config::NebulaConfig;
use crate::recommendation::graph_transport::{parse_nebula_table, NebulaPoolTransport};
use crate::recommendation::schema_consts::{EventId, PostId, ReactionType, ValidAddr};

type Live = GraphClient<NebulaPoolTransport>;

/// A client on the throwaway graph. The pool transport is the one that reports `[ERROR` answers.
async fn live() -> Live {
    let port = std::env::var("NEBULA_LIVE_TEST_PORT").expect("NEBULA_LIVE_TEST_PORT: port of a throwaway NebulaGraph");
    let transport = NebulaPoolTransport::connect(NebulaConfig {
        host: "127.0.0.1".into(),
        port,
        user: "root".into(),
        password: "nebula".into(),
        pool_size: 2,
        use_pool: true,
        skip_version_check: true,
        dlq_rate_limit_per_min: 0,
    })
    .await
    .expect("connect to the throwaway NebulaGraph");
    GraphClient::with_transport(transport)
}

/// Addresses and ids no other test or earlier run has used.
struct Ids(u128);

impl Ids {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Ids(nanos << 8)
    }
    fn addr(&self, n: u128) -> String { format!("0x{:040x}", self.0 + n) }
    fn post(&self, n: u128) -> String { format!("live-{:x}", self.0 + n) }
}

fn user(a: &str) -> ValidAddr { ValidAddr::strict(a).unwrap() }

async fn run(gc: &Live, stmt: &Stmt) -> String {
    gc.execute_write(stmt).await.unwrap_or_else(|e| panic!("refused: {e}\n{stmt}"))
}

async fn follow(gc: &Live, from: &str, to: &str) {
    run(gc, &nql::follows((&user(from), false), (&user(to), false), &EventId::parse("e").unwrap())).await;
}

/// The numeric properties of one edge, in the order asked for.
async fn props(gc: &Live, edge: &str, src: &str, dst: &str, names: &[&str]) -> Vec<f64> {
    let mut out = Vec::new();
    for name in names {
        let q = Stmt::built(format!(
            "USE theragraph;\nFETCH PROP ON {edge} \"{src}\" -> \"{dst}\" YIELD dst(edge) AS d, toFloat({edge}.{name}) AS v;"
        ));
        let rows = parse_nebula_table(&run(gc, &q).await, 1, 2);
        assert_eq!(rows.len(), 1, "{edge}.{name} of {src} -> {dst}");
        out.push(rows[0].1);
    }
    out
}

fn close(a: f64, b: f64) -> bool { (a - b).abs() < 1e-3 }

#[tokio::test]
#[ignore]
async fn friend_reads_find_what_friends_did() {
    let (gc, id) = (live().await, Ids::new());
    let (me, f1, f2, fof) = (id.addr(1), id.addr(2), id.addr(3), id.addr(4));
    let (both, one, bought) = (id.post(1), id.post(2), id.post(3));
    for (a, b) in [(&me, &f1), (&me, &f2), (&f1, &fof), (&f2, &fof)] {
        follow(&gc, a, b).await;
    }
    let e = EventId::parse("e").unwrap();
    let like = ReactionType::parse("like").unwrap();
    // likes are read two steps away (friends of friends); a purchase "like" must not count
    run(&gc, &nql::likes((&user(&fof), false), (&PostId::parse(&both).unwrap(), false), &e, &like, 1.0)).await;
    run(&gc, &nql::likes((&user(&fof), false), (&PostId::parse(&bought).unwrap(), false), &e, &ReactionType::purchase(), 1.0)).await;
    // every other signal is read one step away: two friends on `both`, one on `one`
    for (who, work) in [(&f1, &both), (&f2, &both), (&f1, &one)] {
        let (u, p) = (user(who), PostId::parse(work).unwrap());
        let (u, p) = ((&u, false), (&p, false));
        run(&gc, &nql::view_event(u, p, &e, 60)).await;
        run(&gc, &nql::comments_on(u, p, &e, &crate::recommendation::schema_consts::CommentPreview::sanitize("nice"), true)).await;
        run(&gc, &nql::purchases(u, p, &e)).await;
        run(&gc, &nql::shared(u, p, &e)).await;
        run(&gc, &nql::bookmarked(u, p, &e)).await;
        run(&gc, &nql::vid_watch(u, p, &e, 60, 0.5)).await;
    }

    // works come back under the id the feed uses, without the graph's `post:`
    // one friend of a friend, reached through two friends: 1 * 2.0 + 2 * 1.5
    let likes = gc.get_fof_recommendations(&me).await.unwrap();
    assert_eq!(likes.len(), 1, "{likes:?}");
    assert!(likes[0].0 == both && close(likes[0].1, 5.0), "{likes:?}");

    // (read, score with two friends, score with one)
    let reads = [
        ("view", gc.get_view_event_fof_recommendations(&me).await, 4.0, 1.0),
        ("comment", gc.get_comment_fof_recommendations(&me).await, 4.0, 1.0),
        ("purchase", gc.get_purchase_fof_recommendations(&me).await, 6.0, 3.0),
        ("share", gc.get_shared_fof_recommendations(&me).await, 3.0, 1.5),
        ("bookmark", gc.get_bookmark_fof_recommendations(&me).await, 2.4, 1.2),
        ("vid watch", gc.get_vid_watch_fof_recommendations(&me).await, 4.0, 2.0),
    ];
    for (name, rows, two, single) in reads {
        let rows = rows.unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), [both.as_str(), one.as_str()], "{name}: strongest first");
        assert!(close(rows[0].1, two) && close(rows[1].1, single), "{name}: {rows:?}");
    }
    // someone who follows nobody gets an empty list, not an error
    assert!(gc.get_fof_recommendations(&id.addr(99)).await.unwrap().is_empty());
}

#[tokio::test]
#[ignore]
async fn follow_suggestions_read_every_signal() {
    let (gc, id) = (live().await, Ids::new());
    let (me, f1, f2) = (id.addr(1), id.addr(2), id.addr(3));
    let (followed, engaged, fan, mine, twin, audience, creator) =
        (id.addr(4), id.addr(5), id.addr(6), id.addr(7), id.addr(8), id.addr(9), id.addr(10));
    for (a, b) in [(&me, &f1), (&me, &f2), (&f1, &followed), (&f2, &followed), (&fan, &me), (&audience, &followed)] {
        follow(&gc, a, b).await;
    }
    gc.write_creator_affinity(&f1, &engaged, 30).await;
    gc.write_creator_affinity(&me, &mine, 30).await;
    gc.write_creator_affinity(&audience, &creator, 30).await;
    let slug = format!("g{:x}", id.0 & 0xffff_ffff_ffff);
    for a in [&me, &twin] {
        gc.write_genre_preference_edges(a, &[slug.clone()]).await;
        gc.write_companion_preference_edges(a, &[slug.clone()], &[], 0.8, "night").await;
    }

    let (v, c) = (user(&me), user(&creator));
    let rows = async |q: Stmt| parse_nebula_table(&run(&gc, &q).await, 1, 2);
    let vid = |a: &str, n: f64| vec![(format!("user:{a}"), n)];
    assert_eq!(rows(nql_read::suggest_followed_by_follows(&v)).await, vid(&followed, 2.0));
    assert_eq!(rows(nql_read::suggest_engaged_by_follows(&v)).await, vid(&engaged, 1.0));
    assert_eq!(rows(nql_read::suggest_followers_of_viewer(&v)).await, vid(&fan, 1.0));
    assert_eq!(rows(nql_read::suggest_viewer_engaged(&v)).await, vid(&mine, 1.0));
    assert_eq!(rows(nql_read::creator_audience_follows(&c)).await, vid(&followed, 1.0));
    for edge in ["style_preference", "genre_preference"] {
        let mut got = rows(nql_read::suggest_shared_interests(&v, edge)).await;
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, [vid(&me, 1.0), vid(&twin, 1.0)].concat(), "{edge}");
    }

    // and through the public call: people already followed and the viewer never come back
    let out = gc.get_viewer_suggestions(&me, Some(&creator), 20).await.unwrap();
    let names: Vec<&str> = out.iter().map(|s| s.vid.as_str()).collect();
    assert_eq!(names.first().copied(), Some(format!("user:{followed}").as_str()), "{out:?}");
    for a in [&me, &f1, &f2, &creator] {
        assert!(!names.contains(&format!("user:{a}").as_str()), "{a} suggested: {out:?}");
    }
}

#[tokio::test]
#[ignore]
async fn preferences_are_saved_and_read_back() {
    let (gc, id) = (live().await, Ids::new());
    let me = id.addr(1);
    // a new edge takes the plain value, a second write moves it: 0.9 * 0.7 + 0.4 * 0.3 = 0.75
    gc.write_companion_preference_edges(&me, &["chill".to_string()], &[7], 0.9, "night").await;
    assert!(close(gc.get_style_preferences(&me).await.unwrap()["chill"] as f64, 0.9));
    gc.write_companion_preference_edges(&me, &["chill".to_string()], &[7], 0.4, "night").await;
    assert!(close(gc.get_style_preferences(&me).await.unwrap()["chill"] as f64, 0.75));

    gc.write_genre_preference_edges(&me, &["techno".to_string()]).await;
    let genres = gc.get_genre_preferences(&me).await.unwrap();
    assert!(close(genres["techno"] as f64, 1.0) && close(genres["7"] as f64, 0.75), "{genres:?}");
    // only what the person declared, never what the companion inferred
    assert_eq!(gc.get_declared_genre_slugs(&me).await.unwrap(), ["techno"]);
}

#[tokio::test]
#[ignore]
async fn accumulating_writes_add_up() {
    let (gc, id) = (live().await, Ids::new());
    let (me, creator, post) = (id.addr(1), id.addr(2), id.post(1));
    let (src, dst, crt) = (format!("user:{me}"), format!("post:{post}"), format!("user:{creator}"));
    for secs in [30, 12] {
        gc.write_view_event(&me, &post, "e", secs).await;
        gc.write_vid_watch_edge(&me, &post, "e", secs, 0.5).await;
        gc.write_music_listen_edge(&me, &post, "e", secs, 0.5).await;
    }
    for edge in ["view_event", "vid_watch", "music_listen"] {
        assert_eq!(props(&gc, edge, &src, &dst, &["duration_seconds"]).await, [42.0], "{edge}");
    }
    gc.write_creator_affinity(&me, &creator, 600).await;
    gc.write_music_creator_affinity(&me, &creator, 600, 0.5).await;
    let got = props(&gc, "creator_affinity", &src, &crt, &["total_views", "total_duration_secs", "affinity_score"]).await;
    // 900 seconds in all, counted once
    assert!(got[0] == 2.0 && got[1] == 900.0 && close(got[2], 10.0 * (1.0 - (-0.5f64).exp())), "{got:?}");
}

#[tokio::test]
#[ignore]
async fn served_flag_is_set_and_a_missing_edge_is_not_a_graph_failure() {
    let (gc, id) = (live().await, Ids::new());
    let (me, p1, p2) = (id.addr(1), id.post(1), id.post(2));
    let (src, never) = (format!("user:{me}"), id.post(99));
    gc.write_recommended_to_batch(&me, &[(p1.as_str().into(), 3.0), (p2.as_str().into(), 1.0)]).await.unwrap();
    gc.mark_recommendation_served(&me, &p1).await;
    // a missing edge first in the batch does not stop the ones after it
    gc.mark_recommendations_served_batch(&me, &[never.clone(), p2.clone()]).await;
    for p in [&p1, &p2] {
        let q = Stmt::built(format!(
            "USE theragraph;\nFETCH PROP ON recommended_to \"{src}\" -> \"post:{p}\" YIELD recommended_to.served AS served;"
        ));
        assert!(run(&gc, &q).await.contains("| true"), "{p} not marked served");
    }
    for _ in 0..4 {
        gc.mark_recommendation_served(&me, &never).await;
    }
    assert!(!gc.write_cb.is_open(), "clicks on works never recommended opened the write breaker");
}
