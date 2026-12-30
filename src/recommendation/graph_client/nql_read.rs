//! Typed read-side nGQL builders (stage 2). Like `nql`, every function takes only the
//! validated newtypes, so a raw `&str` cannot reach a `GO FROM "{vid}"` or an
//! `UPDATE EDGE`. The emitted text is pinned by `traversal_goldens.rs`.
//!
//! `fof_simple` also takes `edge_type`/`ts_prop`/`ts_alias` as `&'static str`: those come
//! from the `EDGE_*`/`PROP_*` constants in `traversal.rs`, never from request input.

use super::stmt::Stmt;
use crate::recommendation::follow_suggestions as fs;
use crate::recommendation::schema_consts::{
    PostId, ValidAddr, EDGE_COMMENTS_ON, PROP_COMMENTED_AT, EDGE_CREATOR_AFFINITY, EDGE_FOLLOWS, EDGE_GENRE_PREFERENCE, EDGE_LIKES,
    EDGE_RECOMMENDED_TO, EDGE_STYLE_PREFERENCE, EDGE_VIEW_EVENT, PROP_COMPUTED_AT, PROP_CONFIDENCE,
    PROP_DURATION_SECONDS, PROP_EVENT_TIME, PROP_LIKED_AT, PROP_REACTION_TYPE, PROP_SCORE,
    PROP_SERVED, PROP_SIGNAL_SOURCE, PROP_WEIGHT, SPACE_THERAGRAPH,
};

/// Friends-of-friends via `follows`, then their `likes` (purchase likes excluded).
pub(crate) fn fof_follow_like(user: &ValidAddr) -> Stmt {
    let addr_vid = user.vid();
    Stmt::built(format!(
            r#"USE {space};
GO 1 STEPS FROM "{addr_vid}" OVER {e_follows}
  YIELD dst(edge) AS f_vid, {e_follows}.{p_weight} AS f_weight
| ORDER BY $-.f_weight DESC
| LIMIT 500
| GO 1 STEPS FROM $-.f_vid OVER {e_follows}
  YIELD $-.f_vid AS f_vid, dst(edge) AS fof_vid
| LIMIT 5000
| GROUP BY $-.fof_vid
  YIELD $-.fof_vid AS fof_vid,
        count(DISTINCT $-.f_vid) AS friend_count
| ORDER BY $-.friend_count DESC
| LIMIT 1000
| GO 1 STEPS FROM $-.fof_vid OVER {e_likes}
  WHERE {e_likes}.{p_rt} != "purchase"
  YIELD $-.fof_vid AS fof_vid, $-.friend_count AS friend_count,
        dst(edge) AS n_vid, {e_likes}.{p_weight} AS w, {e_likes}.{p_liked_at} AS liked_at
| LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.fof_vid) AS fof_count,
        sum($-.friend_count) AS friend_paths,
        avg($-.w) AS avg_weight,
        max($-.liked_at) AS most_recent
| YIELD $-.post_id AS post_id,
        ($-.fof_count * 2.0 + $-.friend_paths * 1.5) * $-.avg_weight
            * CASE WHEN $-.most_recent IS NULL OR $-.most_recent > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent) / 86400.0 / 7.0)
               END AS score
| ORDER BY $-.score DESC | LIMIT 50;"#,
            space = SPACE_THERAGRAPH,
            addr_vid = addr_vid,
            e_follows = EDGE_FOLLOWS,
            e_likes = EDGE_LIKES,
            p_weight = PROP_WEIGHT,
            p_liked_at = PROP_LIKED_AT,
            p_rt = PROP_REACTION_TYPE,
        ))
}

/// Friends-of-friends via `follows`, then the `view_event` edges they dwelt on.
pub(crate) fn fof_view_event(user: &ValidAddr) -> Stmt {
    let addr_vid = user.vid();
    Stmt::built(format!(
            r#"USE {space};
GO 1 STEPS FROM "{addr_vid}" OVER {e_follows}
  YIELD dst(edge) AS f_vid, {e_follows}.{p_weight} AS f_weight
| ORDER BY $-.f_weight DESC
| LIMIT 500
| GO 1 STEPS FROM $-.f_vid OVER {e_view_event}
  WHERE {e_view_event}.{p_dur} > 5
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        {e_view_event}.{p_dur} AS dur_secs,
        {e_view_event}.{p_event_time} AS etime
| LIMIT 10000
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
| ORDER BY $-.score DESC | LIMIT 50;"#,
            space = SPACE_THERAGRAPH,
            addr_vid = addr_vid,
            e_follows = EDGE_FOLLOWS,
            e_view_event = EDGE_VIEW_EVENT,
            p_dur = PROP_DURATION_SECONDS,
            p_event_time = PROP_EVENT_TIME,
            p_weight = PROP_WEIGHT,
        ))
}

/// Pass 1 of the viewer suggestions: the VIDs `viewer` already follows.
pub(crate) fn follows_of(viewer: &ValidAddr) -> Stmt {
    let viewer_vid = viewer.vid();
    Stmt::built(format!(
            r#"USE {space};
GO 1 STEPS FROM "{viewer_vid}" OVER {e_follows}
  YIELD dst(edge) AS fid
| LIMIT 2000;"#,
            space = SPACE_THERAGRAPH,
            viewer_vid = viewer_vid,
            e_follows = EDGE_FOLLOWS,
        ))
}

/// Viewer-suggestion signals. Every builder yields a table `(cand, n)`: `cand` is a user VID,
/// `n` the evidence count (distinct connectors, or 1 for a direct edge). The shapes, fan-out
/// ceilings (`follow_suggestions::*`) and ordering (`n DESC, cand ASC`) are pinned by the tests
/// at the bottom of this file. Only validated `ValidAddr` reaches the text.
///
/// Signal 1: follows-of-follows. `n` = distinct people the viewer follows who follow `cand`.
pub(crate) fn suggest_followed_by_follows(viewer: &ValidAddr) -> Stmt {
    Stmt::built(format!(
        r#"USE {space};
GO 1 STEPS FROM "{viewer_vid}" OVER {e_follows}
  YIELD dst(edge) AS c_vid, {e_follows}.{p_weight} AS c_weight
| ORDER BY $-.c_weight DESC
| LIMIT {fan}
| GO 1 STEPS FROM $-.c_vid OVER {e_follows}
  YIELD $-.c_vid AS c_vid, dst(edge) AS cand
| LIMIT {rows}
| GROUP BY $-.cand
  YIELD $-.cand AS cand,
        toFloat(count(DISTINCT $-.c_vid)) AS n
| ORDER BY $-.n DESC, $-.cand ASC | LIMIT {cap};"#,
        space = SPACE_THERAGRAPH,
        viewer_vid = viewer.vid(),
        e_follows = EDGE_FOLLOWS,
        p_weight = PROP_WEIGHT,
        fan = fs::CONNECTOR_FANOUT,
        rows = fs::SECOND_HOP_ROWS,
        cap = fs::SIGNAL_CANDIDATE_CAP,
    ))
}

/// Signal 2: accounts the viewer's follows engaged with (`creator_affinity` = viewed/liked/
/// collected their work). `n` = distinct people the viewer follows.
pub(crate) fn suggest_engaged_by_follows(viewer: &ValidAddr) -> Stmt {
    Stmt::built(format!(
        r#"USE {space};
GO 1 STEPS FROM "{viewer_vid}" OVER {e_follows}
  YIELD dst(edge) AS c_vid, {e_follows}.{p_weight} AS c_weight
| ORDER BY $-.c_weight DESC
| LIMIT {fan}
| GO 1 STEPS FROM $-.c_vid OVER {e_affinity}
  YIELD $-.c_vid AS c_vid, dst(edge) AS cand
| LIMIT {rows}
| GROUP BY $-.cand
  YIELD $-.cand AS cand,
        toFloat(count(DISTINCT $-.c_vid)) AS n
| ORDER BY $-.n DESC, $-.cand ASC | LIMIT {cap};"#,
        space = SPACE_THERAGRAPH,
        viewer_vid = viewer.vid(),
        e_follows = EDGE_FOLLOWS,
        e_affinity = EDGE_CREATOR_AFFINITY,
        p_weight = PROP_WEIGHT,
        fan = fs::CONNECTOR_FANOUT,
        rows = fs::SECOND_HOP_ROWS,
        cap = fs::SIGNAL_CANDIDATE_CAP,
    ))
}

/// Signal 3: people who follow the viewer (reciprocal closeness). `n` is 1.
pub(crate) fn suggest_followers_of_viewer(viewer: &ValidAddr) -> Stmt {
    Stmt::built(format!(
        r#"USE {space};
GO 1 STEPS FROM "{viewer_vid}" OVER {e_follows} REVERSELY
  YIELD src(edge) AS cand, 1.0 AS n
| LIMIT {cap};"#,
        space = SPACE_THERAGRAPH,
        viewer_vid = viewer.vid(),
        e_follows = EDGE_FOLLOWS,
        cap = fs::SIGNAL_CANDIDATE_CAP,
    ))
}

/// Signal 4: accounts the viewer's own engagement points at. `n` is 1.
pub(crate) fn suggest_viewer_engaged(viewer: &ValidAddr) -> Stmt {
    Stmt::built(format!(
        r#"USE {space};
GO 1 STEPS FROM "{viewer_vid}" OVER {e_affinity}
  YIELD dst(edge) AS cand, 1.0 AS n
| LIMIT {cap};"#,
        space = SPACE_THERAGRAPH,
        viewer_vid = viewer.vid(),
        e_affinity = EDGE_CREATOR_AFFINITY,
        cap = fs::SIGNAL_CANDIDATE_CAP,
    ))
}

/// Boost signal 5: users sharing the viewer's declared tags. `tag_edge` is one of
/// `EDGE_STYLE_PREFERENCE` / `EDGE_GENRE_PREFERENCE` (a `&'static str` constant, never input).
/// `n` = shared tags.
pub(crate) fn suggest_shared_interests(viewer: &ValidAddr, tag_edge: &'static str) -> Stmt {
    Stmt::built(format!(
        r#"USE {space};
GO 1 STEPS FROM "{viewer_vid}" OVER {tag_edge}
  YIELD dst(edge) AS tag_vid, {tag_edge}.{p_conf} AS conf
| ORDER BY $-.conf DESC
| LIMIT {tags}
| GO 1 STEPS FROM $-.tag_vid OVER {tag_edge} REVERSELY
  YIELD $-.tag_vid AS tag_vid, src(edge) AS cand
| LIMIT {rows}
| GROUP BY $-.cand
  YIELD $-.cand AS cand,
        toFloat(count(DISTINCT $-.tag_vid)) AS n
| ORDER BY $-.n DESC, $-.cand ASC | LIMIT {cap};"#,
        space = SPACE_THERAGRAPH,
        viewer_vid = viewer.vid(),
        tag_edge = tag_edge,
        p_conf = PROP_CONFIDENCE,
        tags = fs::INTEREST_TAGS,
        rows = fs::INTEREST_ROWS,
        cap = fs::SIGNAL_CANDIDATE_CAP,
    ))
}

/// Boost signal 6: who the viewed creator's audience follows. `n` = distinct audience members.
/// Never a source of candidates on its own (see `follow_suggestions`).
pub(crate) fn creator_audience_follows(creator: &ValidAddr) -> Stmt {
    Stmt::built(format!(
        r#"USE {space};
GO 1 STEPS FROM "{creator_vid}" OVER {e_creator_affinity} REVERSELY
  YIELD src(edge) AS viewer_vid
| LIMIT {fan}
| GO 1 STEPS FROM $-.viewer_vid OVER {e_follows}
  YIELD $-.viewer_vid AS src_vid, dst(edge) AS cand
| LIMIT {rows}
| GROUP BY $-.cand
  YIELD $-.cand AS cand,
        toFloat(count(DISTINCT $-.src_vid)) AS n
| ORDER BY $-.n DESC, $-.cand ASC | LIMIT {cap};"#,
        space = SPACE_THERAGRAPH,
        creator_vid = creator.vid(),
        e_creator_affinity = EDGE_CREATOR_AFFINITY,
        e_follows = EDGE_FOLLOWS,
        fan = fs::AUDIENCE_FANOUT,
        rows = fs::AUDIENCE_ROWS,
        cap = fs::SIGNAL_CANDIDATE_CAP,
    ))
}

/// Parameterised FoF over one signal edge (comment/purchase/share/bookmark/vid_watch).
pub(crate) fn fof_simple(
    user: &ValidAddr,
    edge_type: &str,
    ts_prop: &str,
    ts_alias: &str,
    half_life: f64,
    extra_agg: &str,
    score_expr: &str,
) -> Stmt {
    let addr_vid = user.vid();
    Stmt::built(format!(
            r#"USE {space};
GO 1 STEPS FROM "{addr_vid}" OVER {e_follows}
  YIELD dst(edge) AS f_vid
| LIMIT 200
| GO 1 STEPS FROM $-.f_vid OVER {edge_type}
  YIELD $-.f_vid AS f_vid, dst(edge) AS n_vid,
        {edge_type}.{ts_prop} AS {ts_alias}
| LIMIT 5000
| GROUP BY $-.n_vid
  YIELD $-.n_vid AS post_id,
        count(DISTINCT $-.f_vid) AS friend_count,
{extra_agg}        max($-.{ts_alias}) AS most_recent
| YIELD $-.post_id AS post_id,
        {score_expr}
            * CASE WHEN $-.most_recent IS NULL OR $-.most_recent > timestamp() THEN 1.0
               ELSE exp(-1.0 * toFloat(timestamp() - $-.most_recent) / 86400.0 / {hl})
               END AS score
| ORDER BY $-.score DESC | LIMIT 50;"#,
            space     = SPACE_THERAGRAPH,
            e_follows = EDGE_FOLLOWS,
            edge_type = edge_type,
            ts_prop   = ts_prop,
            ts_alias  = ts_alias,
            hl        = half_life,
        ))
}

/// `style_preference` edges of a user, strongest first.
pub(crate) fn style_preferences(user: &ValidAddr) -> Stmt {
    let addr_vid = user.vid();
    Stmt::built(format!(
            r#"USE {space};
GO FROM "{addr_vid}" OVER {e_style}
  YIELD dst(edge) AS tag_vid, {e_style}.{p_conf} AS conf
| ORDER BY $-.conf DESC
| LIMIT 50;"#,
            space = SPACE_THERAGRAPH,
            addr_vid = addr_vid,
            e_style = EDGE_STYLE_PREFERENCE,
            p_conf = PROP_CONFIDENCE,
        ))
}

/// `genre_preference` edges of a user, strongest first.
pub(crate) fn genre_preferences(user: &ValidAddr) -> Stmt {
    let addr_vid = user.vid();
    Stmt::built(format!(
            r#"USE {space};
GO FROM "{addr_vid}" OVER {e_genre}
  YIELD dst(edge) AS genre_vid, {e_genre}.{p_conf} AS conf
| ORDER BY $-.conf DESC
| LIMIT 50;"#,
            space = SPACE_THERAGRAPH,
            addr_vid = addr_vid,
            e_genre = EDGE_GENRE_PREFERENCE,
            p_conf = PROP_CONFIDENCE,
        ))
}

/// The taste edges a person can ask to have erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TasteEdge {
    /// Every `style_preference` out-edge (only the companion writes them).
    Style,
    /// `genre_preference` out-edges with `source == "companion"`. Declared favourites are never read, so never deleted.
    CompanionGenre,
}

impl TasteEdge {
    pub(crate) fn edge(self) -> &'static str {
        match self {
            Self::Style => EDGE_STYLE_PREFERENCE,
            Self::CompanionGenre => EDGE_GENRE_PREFERENCE,
        }
    }

    /// The prefix every destination VID of this edge must carry.
    pub(crate) fn dst_prefix(self) -> &'static str {
        match self {
            Self::Style => "style:",
            Self::CompanionGenre => "genre:",
        }
    }
}

/// The keys (`src`, `dst`, `rank`) of one kind of a user's taste edges, for deleting them.
pub(crate) fn taste_edges(which: TasteEdge, user: &ValidAddr) -> Stmt {
    let usr_vid = user.vid();
    let filter = match which {
        TasteEdge::Style => String::new(),
        TasteEdge::CompanionGenre => format!(" WHERE {EDGE_GENRE_PREFERENCE}.{PROP_SIGNAL_SOURCE} == \"companion\""),
    };
    Stmt::built(format!(
        "USE {SPACE_THERAGRAPH};\nGO FROM \"{usr_vid}\" OVER {e}{filter} \
         YIELD src(edge) AS src, dst(edge) AS dst, rank(edge) AS rank;",
        e = which.edge(),
    ))
}

/// Flip `served = true` on one `recommended_to` edge (no-op when the edge does not exist).
pub(crate) fn mark_served(user: &ValidAddr, post: &PostId) -> Stmt {
    let addr_vid = user.vid();
    let nft_vid = post.vid();
    Stmt::built(format!(
            r#"USE {space};
UPDATE EDGE ON {e_rec_to} "{addr_vid}" -> "{nft_vid}"@0
SET {p_served} = true,
    {p_computed_at} = now()
WHEN {e_rec_to}.{p_served} == false
YIELD {e_rec_to}.{p_served} AS served;"#,
            space = SPACE_THERAGRAPH,
            e_rec_to = EDGE_RECOMMENDED_TO,
            addr_vid = addr_vid,
            nft_vid = nft_vid,
            p_served = PROP_SERVED,
            p_computed_at = PROP_COMPUTED_AT,
        ))
}

/// The slugs a user DECLARED (`source == "declared"`), strongest first. Companion-inferred edges are excluded.
pub(crate) fn declared_genre_slugs(user: &ValidAddr) -> Stmt {
    let usr_vid = user.vid();
    Stmt::built(format!(
        "USE {space};\nGO FROM \"{usr_vid}\" OVER {e} WHERE {e}.{src} == \"declared\" \
         YIELD dst(edge) AS genre_vid, {e}.{conf} AS conf\n| ORDER BY $-.conf DESC\n| LIMIT 50;",
        space = SPACE_THERAGRAPH,
        e = EDGE_GENRE_PREFERENCE,
        src = PROP_SIGNAL_SOURCE,
        conf = PROP_CONFIDENCE,
    ))
}

/// One `UPDATE EDGE` line (with trailing newline) for the batched mark-served statement.
pub(crate) fn mark_served_line(user: &ValidAddr, post: &PostId) -> Fragment {
    Fragment(format!(
        "UPDATE EDGE ON {e_rec_to} \"{addr_vid}\" -> \"{nft_vid}\"@0 \
         SET {p_served} = true, {p_computed_at} = now() \
         WHEN {e_rec_to}.{p_served} == false \
         YIELD {e_rec_to}.{p_served} AS served;\n",
        e_rec_to = EDGE_RECOMMENDED_TO,
        addr_vid = user.vid(),
        nft_vid = post.vid(),
        p_served = PROP_SERVED,
        p_computed_at = PROP_COMPUTED_AT,
    ))
}

/// The `INSERT VERTEX IF NOT EXISTS user` line (trailing newline) that opens a user's `recommended_to` body.
pub(crate) fn recommended_to_user_vertex(user: &ValidAddr) -> Fragment {
    Fragment(format!(
        "INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES \"{user_vid}\":(\"{addr}\", \"\", 0, 0, 0, 0);\n",
        user_vid = user.vid(),
        addr = user.as_str(),
    ))
}

/// The post-vertex ensure, `recommended_to` INSERT and conditional UPDATE for one served item
/// (3 lines, trailing newline). `sc` is the min-max normalised score.
pub(crate) fn recommended_to_item(user: &ValidAddr, post: &PostId, sc: f32) -> Fragment {
    let (user_vid, nft_vid) = (user.vid(), post.vid());
    Fragment(format!(
        "INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES \"{nft_vid}\":(\"{nft}\", \"\", \"\", 0, 0, \"\", \"\");\n\
         INSERT EDGE IF NOT EXISTS {e_rec_to}({p_score}, {p_served}, {p_computed_at}) VALUES \"{user_vid}\" -> \"{nft_vid}\"@0:({sc}, false, now());\n\
         UPDATE EDGE ON {e_rec_to} \"{user_vid}\" -> \"{nft_vid}\"@0 SET {p_score} = {sc}, {p_computed_at} = now() WHEN {e_rec_to}.{p_served} == false YIELD {e_rec_to}.{p_served} AS served;\n",
        nft = post.as_str(),
        e_rec_to = EDGE_RECOMMENDED_TO,
        p_score = PROP_SCORE,
        p_served = PROP_SERVED,
        p_computed_at = PROP_COMPUTED_AT,
    ))
}

// ── Stage 3: maintenance reads, as `Stmt` ─────────────────────────────────────

/// The two edge types the prune jobs sweep, with the timestamp property each is aged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StaleEdge {
    RecommendedTo,
    CommentsOn,
}

impl StaleEdge {
    pub(crate) fn edge(self) -> &'static str {
        match self {
            Self::RecommendedTo => EDGE_RECOMMENDED_TO,
            Self::CommentsOn => EDGE_COMMENTS_ON,
        }
    }

    fn timestamp_prop(self) -> &'static str {
        match self {
            Self::RecommendedTo => PROP_COMPUTED_AT,
            Self::CommentsOn => PROP_COMMENTED_AT,
        }
    }
}

/// `LOOKUP` the edges of `which` whose timestamp is older than `cutoff` (unix seconds),
/// yielding `src`, `dst`, `rank`. The only interpolated value is the number.
pub(crate) fn stale_edges_lookup(which: StaleEdge, cutoff: u64) -> Stmt {
    let (e, p) = (which.edge(), which.timestamp_prop());
    Stmt::built(format!(
        "USE {SPACE_THERAGRAPH}; LOOKUP ON {e} WHERE {e}.{p} < {cutoff} \
         YIELD src(edge) AS src, dst(edge) AS dst, rank(edge) AS rank;"
    ))
}

/// The startup schema gate: `FETCH PROP` of the `schema_meta` vertex's `version`. No inputs.
pub(crate) fn schema_meta_version() -> Stmt {
    Stmt::built(format!(
        "USE {SPACE_THERAGRAPH}; FETCH PROP ON schema_meta \"schema_meta\" YIELD properties(vertex).version AS version;"
    ))
}

// ── Multi-statement scripts built from fragments ──────────────────────────────

/// One or more complete `;\n`-terminated statements, made only by the fragment builders
/// above. It is not executable on its own: a `Script` adds the `USE` preamble and becomes a `Stmt`.
pub(crate) struct Fragment(String);

/// Fragments accumulated under one shared `USE {space};\n` preamble.
pub(crate) struct Script(String);

impl Script {
    pub(crate) fn with_capacity(bytes: usize) -> Self {
        Self(String::with_capacity(bytes))
    }

    pub(crate) fn push(&mut self, f: Fragment) {
        self.0.push_str(&f.0);
    }

    /// Append another script's fragments (the preamble is added once, in `into_stmt`).
    pub(crate) fn append(&mut self, other: Script) {
        self.0.push_str(&other.0);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn into_stmt(self) -> Stmt {
        Stmt::built(format!("USE {SPACE_THERAGRAPH};\n{}", self.0))
    }
}

#[cfg(test)]
mod suggest_tests {
    use super::*;

    const A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn addr() -> ValidAddr {
        ValidAddr::normalizing(A).unwrap()
    }

    fn all() -> Vec<Stmt> {
        vec![
            suggest_followed_by_follows(&addr()),
            suggest_engaged_by_follows(&addr()),
            suggest_followers_of_viewer(&addr()),
            suggest_viewer_engaged(&addr()),
            suggest_shared_interests(&addr(), EDGE_STYLE_PREFERENCE),
            suggest_shared_interests(&addr(), EDGE_GENRE_PREFERENCE),
            creator_audience_follows(&addr()),
        ]
    }

    #[test]
    fn follows_of_follows_shape() {
        let q = suggest_followed_by_follows(&addr());
        assert_eq!(q.as_str(), r####"USE theragraph;
GO 1 STEPS FROM "user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" OVER follows YIELD dst(edge) AS c_vid, follows.weight AS c_weight | ORDER BY $-.c_weight DESC | LIMIT 200 | GO 1 STEPS FROM $-.c_vid OVER follows YIELD $-.c_vid AS c_vid, dst(edge) AS cand | LIMIT 5000 | GROUP BY $-.cand YIELD $-.cand AS cand, toFloat(count(DISTINCT $-.c_vid)) AS n | ORDER BY $-.n DESC, $-.cand ASC | LIMIT 400;"####);
    }

    #[test]
    fn every_signal_is_viewer_rooted_capped_and_ordered() {
        for q in all() {
            let t = q.as_str();
            assert!(t.starts_with("USE theragraph;\nGO 1 STEPS FROM \"user:"), "{t}");
            assert!(t.trim_end().ends_with(';'));
            // a LIMIT on every hop: a hub account cannot make the walk unbounded
            let hops = t.matches("GO 1 STEPS").count();
            assert!(t.matches("LIMIT").count() >= hops, "{t}");
            assert_eq!(t.matches(';').count(), 2, "one USE + one statement: {t}");
        }
        for q in [suggest_followed_by_follows(&addr()), suggest_engaged_by_follows(&addr()),
                  suggest_shared_interests(&addr(), EDGE_STYLE_PREFERENCE), creator_audience_follows(&addr())] {
            assert!(q.as_str().contains("ORDER BY $-.n DESC, $-.cand ASC | LIMIT 400"));
        }
    }

    #[test]
    fn direct_edge_signals_use_the_right_direction() {
        let f = suggest_followers_of_viewer(&addr());
        assert!(f.as_str().contains("OVER follows REVERSELY"));
        assert!(f.as_str().contains("src(edge) AS cand, 1.0 AS n"));
        let e = suggest_viewer_engaged(&addr());
        assert!(e.as_str().contains("OVER creator_affinity YIELD"));
        assert!(!e.as_str().contains("REVERSELY"));
    }

    #[test]
    fn interests_walk_back_from_the_tags_only() {
        let g = suggest_shared_interests(&addr(), EDGE_GENRE_PREFERENCE);
        assert!(g.as_str().contains("OVER genre_preference YIELD"));
        assert!(g.as_str().contains("OVER genre_preference REVERSELY"));
        assert!(g.as_str().contains("| LIMIT 20 |"));
        assert!(g.as_str().contains("| LIMIT 3000 |"));
    }

    #[test]
    fn audience_signal_is_capped() {
        let q = creator_audience_follows(&addr());
        assert!(q.as_str().contains("| LIMIT 300 |"));
        assert!(q.as_str().contains("| LIMIT 10000 |"));
    }

    #[test]
    fn hostile_addresses_never_become_a_vid() {
        for bad in [
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" OVER follows; DROP SPACE theragraph; --",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
            "\"; DELETE VERTEX \"x",
            "",
            "0x1",
        ] {
            assert!(ValidAddr::normalizing(bad).is_none(), "{bad}");
        }
        // and the only text that can reach a builder carries no quote or semicolon of its own
        for q in all() {
            let body = q.as_str().replace(&addr().vid(), "");
            assert!(!body.contains("DROP") && !body.contains("DELETE"));
        }
    }
}
