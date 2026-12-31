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
async fn one_read_finds_everything_friends_did() {
    let (gc, id) = (live().await, Ids::new());
    let (me, f1, f2, stranger) = (id.addr(1), id.addr(2), id.addr(3), id.addr(4));
    let (both, one, bought, passed, far) = (id.post(1), id.post(2), id.post(3), id.post(4), id.post(5));
    for (a, b) in [(&me, &f1), (&me, &f2), (&f1, &stranger)] {
        follow(&gc, a, b).await;
    }
    let e = EventId::parse("e").unwrap();
    let like = ReactionType::parse("like").unwrap();
    // two friends did everything to `both`, one friend did everything to `one`
    for (who, work) in [(&f1, &both), (&f2, &both), (&f1, &one)] {
        let (u, p) = (user(who), PostId::parse(work).unwrap());
        let (u, p) = ((&u, false), (&p, false));
        run(&gc, &nql::likes(u, p, &e, &like, 1.0)).await;
        run(&gc, &nql::view_event(u, p, &e, 60)).await;
        run(&gc, &nql::comments_on(u, p, &e, &crate::recommendation::schema_consts::CommentPreview::sanitize("nice"), true)).await;
        run(&gc, &nql::purchases(u, p, &e)).await;
        run(&gc, &nql::shared(u, p, &e)).await;
        run(&gc, &nql::bookmarked(u, p, &e)).await;
        run(&gc, &nql::vid_watch(u, p, &e, 60, 0.5)).await;
        gc.write_music_listen_edge(who, work, "e", 60, 0.5).await;
    }
    // not counted: the copy of a purchase kept in `likes`, a scroll past, and what a stranger liked
    run(&gc, &nql::likes((&user(&f1), false), (&PostId::parse(&bought).unwrap(), false), &e, &ReactionType::purchase(), 1.0)).await;
    run(&gc, &nql::view_event((&user(&f1), false), (&PostId::parse(&passed).unwrap(), false), &e, 5)).await;
    run(&gc, &nql::likes((&user(&stranger), false), (&PostId::parse(&far).unwrap(), false), &e, &like, 1.0)).await;

    // the eight weights add up to 0.71; one friend now gives 1/2 of each, two friends 2/3
    let got = gc.refresh_friend_scores(&me).await.unwrap();
    assert_eq!(got.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), [both.as_str(), one.as_str()], "{got:?}");
    assert!(close(got[0].1 as f64, 0.71 * 2.0 / 3.0) && close(got[1].1 as f64, 0.71 / 2.0), "{got:?}");
    // someone who follows nobody gets an empty list, not an error
    assert!(gc.refresh_friend_scores(&id.addr(99)).await.unwrap().is_empty());
}

#[tokio::test]
#[ignore]
async fn a_friends_works_come_with_the_follow_and_go_with_the_unfollow() {
    let (gc, id) = (live().await, Ids::new());
    let (me, f1, f2) = (id.addr(1), id.addr(2), id.addr(3));
    let (w1, w2) = (id.post(1), id.post(2));
    let e = EventId::parse("e").unwrap();
    for (who, work) in [(&f1, &w1), (&f2, &w2)] {
        run(&gc, &nql::purchases((&user(who), false), (&PostId::parse(work).unwrap(), false), &e)).await;
    }
    let works = async |follows: &[&String]| {
        let follows: Vec<String> = follows.iter().map(|a| a.to_string()).collect();
        let mut got: Vec<String> = gc.sync_friends(&me, &follows).await.unwrap().into_iter().map(|s| s.0).collect();
        got.sort();
        got
    };
    assert_eq!(works(&[&f1]).await, [w1.clone()]);
    assert_eq!(works(&[&f1, &f2]).await, [w1.clone(), w2.clone()]);
    assert_eq!(works(&[&f2]).await, [w2.clone()], "the unfollowed person must stop counting");
    assert!(works(&[]).await.is_empty());
    // a full statement of new follows, and of removed ones, is accepted by the server
    let many: Vec<String> = (100..195).map(|n| id.addr(n)).collect();
    assert_eq!(works(&many.iter().chain([&f1]).collect::<Vec<_>>()).await, [w1]);
    let left = run(&gc, &nql_read::follows_of(&user(&me), 1000)).await;
    assert_eq!(crate::recommendation::follow_suggestions::parse_vid_column(&left).len(), 96);
    assert!(works(&[]).await.is_empty());
}

/// The console cuts a line over 4,096 bytes, which no mock does: a long list must still be erased.
#[tokio::test]
#[ignore]
async fn a_long_taste_list_is_erased_whole() {
    let (gc, id) = (live().await, Ids::new());
    let me = id.addr(1);
    let tags: Vec<String> = (0..90).map(|n| format!("a-long-style-name-{:x}-{n}", id.0 & 0xffff)).collect();
    for some in tags.chunks(10) {
        gc.write_companion_preference_edges(&me, some, &[], 0.8, "night").await;
    }
    assert_eq!(gc.erase_companion_taste(&me).await.unwrap(), 90);
    assert_eq!(gc.erase_companion_taste(&me).await.unwrap(), 0, "a second erase must find nothing");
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
