//! Typed read-side nGQL builders (stage 2). Like `nql`, every function takes only the
//! validated newtypes, so a raw `&str` cannot reach a `GO FROM "{vid}"` or an
//! `UPDATE EDGE`. The emitted text is pinned by `traversal_goldens.rs`.

use super::stmt::Stmt;
use crate::recommendation::follow_suggestions as fs;
use crate::recommendation::friends;
use crate::recommendation::schema_consts::{
    ValidAddr, EDGE_COMMENTS_ON, PROP_COMMENTED_AT, EDGE_CREATOR_AFFINITY, EDGE_FOLLOWS, EDGE_GENRE_PREFERENCE, EDGE_LIKES,
    EDGE_STYLE_PREFERENCE, EDGE_VIEW_EVENT, PROP_CONFIDENCE,
    PROP_DURATION_SECONDS, PROP_REACTION_TYPE,
    PROP_SIGNAL_SOURCE, PROP_WEIGHT, SPACE_THERAGRAPH,
};

/// Everything the people `user` follows did to works, newest first: one row per action,
/// `(friend, work, kind, at, secs)`. No scoring here: `friends::friend_scores` does it.
///
/// `likes` also holds a copy of every purchase (`reaction_type == "purchase"`), left out so that
/// buying counts once. Over several edge types a property an edge does not have reads as NULL.
pub(crate) fn friend_actions(user: &ValidAddr) -> Stmt {
    let edges: Vec<&str> = friends::SIGNALS.iter().map(|s| s.edge).collect();
    let times: Vec<String> = friends::SIGNALS.iter().map(|s| format!("properties(edge).{}", s.at)).collect();
    Stmt::built(format!(
            r#"USE {space};
GO 1 STEPS FROM "{addr_vid}" OVER {e_follows}
  YIELD dst(edge) AS friend, {e_follows}.{p_weight} AS closeness
| ORDER BY $-.closeness DESC
| LIMIT {friends_read}
| GO 1 STEPS FROM $-.friend OVER {edges}
  WHERE (type(edge) != "{e_likes}" OR properties(edge).{p_rt} != "purchase")
    AND (type(edge) != "{e_view}" OR properties(edge).{p_dur} > {min_secs})
  YIELD $-.friend AS friend, dst(edge) AS work, type(edge) AS kind,
        coalesce({times}) AS at, properties(edge).{p_dur} AS secs
| ORDER BY $-.at DESC
| LIMIT {actions_read};"#,
            space = SPACE_THERAGRAPH,
            addr_vid = user.vid(),
            e_follows = EDGE_FOLLOWS,
            p_weight = PROP_WEIGHT,
            friends_read = friends::FRIENDS_READ,
            edges = edges.join(", "),
            e_likes = EDGE_LIKES,
            p_rt = PROP_REACTION_TYPE,
            e_view = EDGE_VIEW_EVENT,
            p_dur = PROP_DURATION_SECONDS,
            min_secs = friends::VIEW_MIN_SECS,
            times = times.join(", "),
            actions_read = friends::ACTIONS_READ,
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

// ── Stage 3: maintenance reads, as `Stmt` ─────────────────────────────────────

/// `LOOKUP` the `comments_on` edges written before `cutoff` (unix seconds), yielding `src`, `dst`,
/// `rank`. The only interpolated value is the number.
pub(crate) fn stale_comments_lookup(cutoff: u64) -> Stmt {
    Stmt::built(format!(
        "USE {SPACE_THERAGRAPH}; LOOKUP ON {EDGE_COMMENTS_ON} WHERE {EDGE_COMMENTS_ON}.{PROP_COMMENTED_AT} < {cutoff} \
         YIELD src(edge) AS src, dst(edge) AS dst, rank(edge) AS rank;"
    ))
}

/// The startup schema gate: `FETCH PROP` of the `schema_meta` vertex's `version`. No inputs.
pub(crate) fn schema_meta_version() -> Stmt {
    Stmt::built(format!(
        "USE {SPACE_THERAGRAPH}; FETCH PROP ON schema_meta \"schema_meta\" YIELD properties(vertex).version AS version;"
    ))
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
