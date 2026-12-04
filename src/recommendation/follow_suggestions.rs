//! Follow suggestions computed from the VIEWER'S OWN graph (pure ranking, no I/O).
//!
//! Design (delegated, 2026-12-04). The old walk started at the viewed creator's audience, so a
//! viewer with no edges still got a popularity-flavoured list and the viewer's edges only
//! subtracted already-followed users. Here every candidate must be justified by an edge that
//! starts at the viewer or at someone the viewer follows.
//!
//! Evidence signals (each one is a real edge, each one alone is enough to be suggested):
//!   1. `followed_by_your_follows`  follows-of-follows: score `3.0 * connectors`
//!      (`connectors` = distinct people the viewer follows who also follow the candidate, cap 20).
//!   2. `engaged_by_your_follows`   accounts whose work the viewer's follows viewed/liked/collected
//!      (`creator_affinity` of the viewer's follows): `2.0 * connectors` (cap 20).
//!   3. `follows_you`               the candidate follows the viewer, the viewer does not follow
//!      back (reciprocal closeness): flat `4.0`.
//!   4. `you_engaged`               accounts the viewer's own `creator_affinity` points at but who
//!      are not followed yet: flat `2.5`.
//!
//! Boost-only signals (they raise a candidate that already has evidence, never create one):
//!   5. shared interests: viewer's `style_preference`/`genre_preference` tags shared with the
//!      candidate, `0.5 * tags` (cap 5 tags).
//!   6. the viewed creator's audience follows the candidate (the old signal, now only ONE
//!      signal and only when `viewing_address` was given): `0.2 * n` (cap 10).
//!
//! Minimum evidence: a candidate with none of signals 1-4 is dropped. With no evidence at all
//! the result is EMPTY, never a popularity fallback.
//!
//! Excluded: the viewer, everyone the viewer already follows, the viewed creator, and every vid
//! that is not a `user:` vertex. The graph models no block/mute edges, so those are filtered by
//! the caller (the Elixir controller applies the real-account and block filters).
//!
//! Order: score descending, ties broken by address ascending (deterministic). The reason is the
//! evidence signal that contributed most to the score (ties: the order of the list above).
//! `connectors` is the largest connector count of signals 1-2 (0 for direct-edge reasons).

use std::collections::{HashMap, HashSet};

/// Hard ceilings. They bound the traversal fan-out so a hub account cannot explode a query;
/// the nGQL builders in `nql_read` read them too.
pub const MAX_RESULTS: usize = 50;
/// People the viewer follows that are used as connectors.
pub const CONNECTOR_FANOUT: usize = 200;
/// Rows kept after the second hop (before grouping).
pub const SECOND_HOP_ROWS: usize = 5_000;
/// Candidates a single signal query may return.
pub const SIGNAL_CANDIDATE_CAP: usize = 400;
/// Tags used from the viewer's declared interests, and rows kept when walking back from them.
pub const INTEREST_TAGS: usize = 20;
pub const INTEREST_ROWS: usize = 3_000;
/// Viewed creator's audience members walked, and rows kept after their follows.
pub const AUDIENCE_FANOUT: usize = 300;
pub const AUDIENCE_ROWS: usize = 10_000;

pub const REASON_FOLLOWED_BY_FOLLOWS: &str = "followed_by_your_follows";
pub const REASON_ENGAGED_BY_FOLLOWS: &str = "engaged_by_your_follows";
pub const REASON_FOLLOWS_YOU: &str = "follows_you";
pub const REASON_YOU_ENGAGED: &str = "you_engaged";

/// Everything the graph returned for one viewer. Rows are `(vid, count)` as decoded from the
/// `(cand, n)` tables; vids carry the `user:` prefix.
#[derive(Debug, Default, Clone)]
pub struct SuggestionSignals {
    pub viewer_vid: String,
    /// The viewed creator's vid, excluded from the result when present.
    pub viewing_creator_vid: Option<String>,
    pub already_following: HashSet<String>,
    pub followed_by_follows: Vec<(String, f64)>,
    pub engaged_by_follows: Vec<(String, f64)>,
    pub follows_you: Vec<(String, f64)>,
    pub you_engaged: Vec<(String, f64)>,
    pub shared_interests: Vec<(String, f64)>,
    pub audience_follows: Vec<(String, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankedSuggestion {
    /// `user:0x...` vertex id.
    pub vid: String,
    pub score: f64,
    pub reason: &'static str,
    pub connectors: u32,
}

#[derive(Default)]
struct Acc {
    fof: f64,
    engaged: f64,
    follows_you: bool,
    you_engaged: bool,
    tags: f64,
    audience: f64,
}

fn clean(n: f64) -> f64 {
    if n.is_finite() && n > 0.0 { n.floor() } else { 0.0 }
}

fn fold<F: Fn(&mut Acc, f64)>(map: &mut HashMap<String, Acc>, rows: &[(String, f64)], set: F) {
    for (vid, n) in rows {
        if !vid.starts_with("user:") {
            continue;
        }
        let n = clean(*n).max(1.0); // a row is an edge: at least 1
        set(map.entry(vid.clone()).or_default(), n);
    }
}

/// Rank the candidates. Pure: same input, same output order.
pub fn rank_suggestions(signals: &SuggestionSignals, limit: usize) -> Vec<RankedSuggestion> {
    let limit = limit.min(MAX_RESULTS);
    if limit == 0 {
        return Vec::new();
    }
    let mut acc: HashMap<String, Acc> = HashMap::new();
    // Duplicate rows for one candidate: keep the larger count, never sum (a re-run of the
    // same traversal must not double a score).
    fold(&mut acc, &signals.followed_by_follows, |a, n| a.fof = a.fof.max(n));
    fold(&mut acc, &signals.engaged_by_follows, |a, n| a.engaged = a.engaged.max(n));
    fold(&mut acc, &signals.follows_you, |a, _| a.follows_you = true);
    fold(&mut acc, &signals.you_engaged, |a, _| a.you_engaged = true);
    // Interest rows for the same tag edge type can repeat per edge type: sum them.
    fold(&mut acc, &signals.shared_interests, |a, n| a.tags += n);
    fold(&mut acc, &signals.audience_follows, |a, n| a.audience = a.audience.max(n));

    let mut out: Vec<RankedSuggestion> = acc
        .into_iter()
        .filter(|(vid, _)| {
            vid != &signals.viewer_vid
                && signals.viewing_creator_vid.as_deref() != Some(vid.as_str())
                && !signals.already_following.contains(vid)
        })
        .filter_map(|(vid, a)| {
            // Contributions in reason-priority order.
            let contributions = [
                (REASON_FOLLOWED_BY_FOLLOWS, 3.0 * a.fof.min(20.0)),
                (REASON_ENGAGED_BY_FOLLOWS, 2.0 * a.engaged.min(20.0)),
                (REASON_FOLLOWS_YOU, if a.follows_you { 4.0 } else { 0.0 }),
                (REASON_YOU_ENGAGED, if a.you_engaged { 2.5 } else { 0.0 }),
            ];
            let evidence: f64 = contributions.iter().map(|(_, c)| c).sum();
            if evidence <= 0.0 {
                return None; // minimum-evidence rule
            }
            let mut reason = contributions[0].0;
            let mut best = contributions[0].1;
            for (r, c) in &contributions[1..] {
                if *c > best {
                    best = *c;
                    reason = r;
                }
            }
            let score = evidence + 0.5 * a.tags.min(5.0) + 0.2 * a.audience.min(10.0);
            let connectors = a.fof.max(a.engaged) as u32;
            Some(RankedSuggestion { vid, score, reason, connectors })
        })
        .collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.vid.cmp(&b.vid)));
    out.truncate(limit);
    out
}

/// Decode a one-column nebula table of vids (`follows_of`): header and border rows skipped.
pub fn parse_vid_column(output: &str) -> HashSet<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('+'))
        .filter_map(|l| l.split('|').map(str::trim).nth(1))
        .map(|c| c.trim_matches('"'))
        .filter(|v| v.starts_with("user:") && !v.contains(' '))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: &str = "user:0xvvvv";
    fn u(s: &str) -> String { format!("user:0x{s}") }
    fn sig() -> SuggestionSignals {
        SuggestionSignals { viewer_vid: V.into(), ..Default::default() }
    }

    #[test]
    fn no_edges_is_empty_even_with_audience_and_interests() {
        let mut s = sig();
        s.audience_follows = vec![(u("a1"), 50.0), (u("a2"), 40.0)];
        s.shared_interests = vec![(u("a1"), 5.0)];
        assert!(rank_suggestions(&s, 20).is_empty());
        assert!(rank_suggestions(&sig(), 20).is_empty());
    }

    #[test]
    fn follows_of_follows_scores_by_distinct_connectors() {
        let mut s = sig();
        s.followed_by_follows = vec![(u("a1"), 1.0), (u("b2"), 3.0)];
        let r = rank_suggestions(&s, 20);
        assert_eq!(r[0].vid, u("b2"));
        assert_eq!(r[0].reason, REASON_FOLLOWED_BY_FOLLOWS);
        assert_eq!(r[0].connectors, 3);
        assert_eq!(r[0].score, 9.0);
        assert_eq!(r[1].vid, u("a1"));
    }

    #[test]
    fn each_signal_alone_is_evidence_with_its_reason() {
        let mut s = sig();
        s.engaged_by_follows = vec![(u("e1"), 2.0)];
        s.follows_you = vec![(u("f1"), 1.0)];
        s.you_engaged = vec![(u("y1"), 1.0)];
        let r = rank_suggestions(&s, 20);
        let reason = |v: &str| r.iter().find(|x| x.vid == u(v)).unwrap();
        assert_eq!(reason("e1").reason, REASON_ENGAGED_BY_FOLLOWS);
        assert_eq!(reason("e1").connectors, 2);
        assert_eq!(reason("f1").reason, REASON_FOLLOWS_YOU);
        assert_eq!(reason("f1").connectors, 0);
        assert_eq!(reason("y1").reason, REASON_YOU_ENGAGED);
    }

    #[test]
    fn boosts_raise_but_never_create() {
        let mut s = sig();
        s.follows_you = vec![(u("f1"), 1.0)];
        s.shared_interests = vec![(u("f1"), 4.0), (u("ghost"), 5.0)];
        s.audience_follows = vec![(u("f1"), 10.0), (u("ghost"), 99.0)];
        let r = rank_suggestions(&s, 20);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].vid, u("f1"));
        assert_eq!(r[0].score, 4.0 + 2.0 + 2.0);
        assert_eq!(r[0].reason, REASON_FOLLOWS_YOU); // boosts never change the reason
    }

    #[test]
    fn excludes_viewer_followed_creator_and_non_users() {
        let mut s = sig();
        s.already_following.insert(u("fol"));
        s.viewing_creator_vid = Some(u("cre"));
        s.followed_by_follows = vec![
            (V.into(), 9.0),
            (u("fol"), 9.0),
            (u("cre"), 9.0),
            ("genre:jazz".into(), 9.0),
            (u("ok"), 1.0),
        ];
        let r = rank_suggestions(&s, 20);
        assert_eq!(r.iter().map(|x| x.vid.as_str()).collect::<Vec<_>>(), vec![u("ok")]);
    }

    #[test]
    fn deterministic_order_ties_by_address_and_input_order_irrelevant() {
        let mut s = sig();
        s.followed_by_follows = vec![(u("c3"), 2.0), (u("a1"), 2.0), (u("b2"), 2.0)];
        let mut s2 = s.clone();
        s2.followed_by_follows.reverse();
        let a = rank_suggestions(&s, 20);
        assert_eq!(a, rank_suggestions(&s2, 20));
        assert_eq!(a.iter().map(|x| x.vid.clone()).collect::<Vec<_>>(), vec![u("a1"), u("b2"), u("c3")]);
    }

    #[test]
    fn limit_is_capped_and_hub_counts_are_bounded() {
        let mut s = sig();
        s.followed_by_follows = (0..200).map(|i| (u(&format!("{i:04}")), 1.0)).collect();
        assert_eq!(rank_suggestions(&s, 1000).len(), MAX_RESULTS);
        assert!(rank_suggestions(&s, 0).is_empty());
        s.followed_by_follows = vec![(u("hub"), 10_000.0)];
        assert_eq!(rank_suggestions(&s, 5)[0].score, 60.0);
    }

    #[test]
    fn duplicates_do_not_double_and_bad_counts_are_safe() {
        let mut s = sig();
        s.followed_by_follows = vec![(u("a1"), 2.0), (u("a1"), 2.0), (u("n1"), f64::NAN), (u("n2"), -3.0)];
        let r = rank_suggestions(&s, 20);
        let a1 = r.iter().find(|x| x.vid == u("a1")).unwrap();
        assert_eq!(a1.score, 6.0);
        // a row is still an edge: NaN/negative counts degrade to 1 connector, never panic
        assert!(r.iter().all(|x| x.score.is_finite()));
    }

    #[test]
    fn parses_the_follows_table() {
        let out = "+-----------+\n| fid       |\n+-----------+\n| \"user:0xa\" |\n| \"user:0xb\" |\n+-----------+\n";
        let set = parse_vid_column(out);
        assert_eq!(set.len(), 2);
        assert!(set.contains("user:0xa") && set.contains("user:0xb"));
        assert!(parse_vid_column("").is_empty());
    }

    #[test]
    fn reason_is_the_largest_contribution() {
        let mut s = sig();
        s.followed_by_follows = vec![(u("a1"), 1.0)]; // 3.0
        s.follows_you = vec![(u("a1"), 1.0)]; // 4.0
        let r = rank_suggestions(&s, 5);
        assert_eq!(r[0].reason, REASON_FOLLOWS_YOU);
        assert_eq!(r[0].score, 7.0);
        assert_eq!(r[0].connectors, 1);
    }
}
