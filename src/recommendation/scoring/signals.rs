//! What is known about the viewer beyond their stored taste, and what each part adds to a work.
//!
//! Loaded once per feed (`engine::boost::load_signals`) and added in one step by
//! `ScoringSession::score`, before the order is decided and before each creator is cut to one work,
//! so no signal arrives too late to matter.

use std::collections::HashMap;

use super::ScoredNft;

/// Board dwell on a tag (written by Elixir, 0 to 10).
const TOPIC_WEIGHT: f32 = 0.15;
/// A style that came up in companion chat. Weaker than a like or a purchase, which move
/// `tag_preferences` directly.
const STYLE_WEIGHT: f32 = 0.10;
/// A genre the person declared. Same tier as style: explicit and rarely changed.
const GENRE_WEIGHT: f32 = 0.10;
/// What the person touched in this session, tags and creators together, adds at most half of this.
const SESSION_WEIGHT: f32 = 0.25;

/// An empty map means the signal is absent and adds nothing.
#[derive(Debug, Default)]
pub struct Signals {
    /// Work → what friends add to its score, already weighted (see `recommendation::friends`).
    pub friends: HashMap<Box<str>, f32>,
    /// Tag → board dwell, 0 to 10.
    pub topics: HashMap<Box<str>, f32>,
    /// Tag → confidence, 0 to 1.
    pub styles: HashMap<Box<str>, f32>,
    /// Genre slug, which is also a tag → confidence, 0 to 1.
    pub genres: HashMap<Box<str>, f32>,
    /// Tag → how much of this session it holds, 0 to 1.
    pub session_tags: HashMap<Box<str>, f32>,
    /// Creator → how much of this session they hold, 0 to 1.
    pub session_creators: HashMap<Box<str>, f32>,
}

impl Signals {
    /// Everything the signals add to one work's score.
    pub(super) fn lift(&self, work: &ScoredNft) -> f32 {
        let best = |by_tag: &HashMap<Box<str>, f32>| {
            work.tags.iter().filter_map(|t| by_tag.get(t.as_ref())).fold(0.0f32, |a, b| a.max(*b))
        };
        let session_tags: f32 = work.tags.iter().filter_map(|t| self.session_tags.get(t.as_ref())).sum();
        let session_creator = self.session_creators.get(work.creator_address.as_ref()).copied().unwrap_or(0.0);
        let session = (session_tags.min(0.5) + session_creator.min(0.5) * 0.5).min(0.5);

        self.friends.get(work.nft_id.as_ref()).copied().unwrap_or(0.0)
            + (best(&self.topics) / 10.0).min(1.0) * TOPIC_WEIGHT
            + best(&self.styles).min(1.0) * STYLE_WEIGHT
            + best(&self.genres).min(1.0) * GENRE_WEIGHT
            + session * SESSION_WEIGHT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recommendation::candidate_repository::CandidateNft;
    use crate::recommendation::features::ScoringFeatures;
    use crate::recommendation::preferences::UserPreferences;
    use crate::recommendation::scoring::{RecommendationReason, ScoringContext, ScoringSession, ScoringStrategy};
    use crate::token_id::TokenId;

    /// Scores a work by its content type, read as a number, so a test can say what the base is.
    struct Base;
    impl ScoringStrategy for Base {
        fn score(&self, ctx: &ScoringContext<'_>) -> (f32, RecommendationReason) {
            (ctx.contract_type.parse().unwrap(), RecommendationReason::Discovery)
        }
    }

    /// Rank `(work, creator, base score)` with these signals; gives `(work, score)`, best first.
    fn rank(works: &[(&str, &str, f32)], signals: Signals) -> Vec<(String, f32)> {
        let candidates: Vec<(CandidateNft, Option<ScoringFeatures>)> = works
            .iter()
            .map(|(id, creator, base)| {
                let work = CandidateNft {
                    id: Some(id.to_string()),
                    token_id: Some(TokenId::from(1u64)),
                    contract_address: "0xc".into(),
                    contract_type: Some(base.to_string()),
                    creator_address: creator.to_string(),
                    created_at: None,
                    ai_factor: 1.0,
                };
                (work, None)
            })
            .collect();
        ScoringSession::new(Box::new(Base), UserPreferences::default(), signals)
            .score(candidates)
            .into_iter()
            .map(|w| (w.nft_id.to_string(), w.score))
            .collect()
    }
    fn map(pairs: &[(&str, f32)]) -> HashMap<Box<str>, f32> {
        pairs.iter().map(|(k, v)| ((*k).into(), *v)).collect()
    }
    fn names(ranked: &[(String, f32)]) -> Vec<&str> {
        ranked.iter().map(|w| w.0.as_str()).collect()
    }

    /// The signals used to arrive after each creator was cut to one work, so the work a friend
    /// picked was already gone.
    #[test]
    fn the_work_friends_picked_is_the_one_kept_for_its_creator() {
        let works = [("a1", "ana", 0.50), ("a2", "ana", 0.45), ("b", "bo", 0.48)];
        assert_eq!(names(&rank(&works, Signals::default())), ["a1", "b"]);
        let friends = Signals { friends: map(&[("a2", 0.10)]), ..Default::default() };
        let got = rank(&works, friends);
        assert_eq!(names(&got), ["a2", "b"]);
        assert!((got[0].1 - 0.55).abs() < 1e-6);
    }

    /// Each signal used to be cut off at 1.0 on its own, which made the best works tie.
    #[test]
    fn works_past_the_top_of_the_scale_keep_their_order() {
        let works = [("good", "a", 0.95), ("better", "b", 0.95), ("best", "c", 0.95)];
        let friends = map(&[("good", 0.10), ("better", 0.20), ("best", 0.30)]);
        let got = rank(&works, Signals { friends, ..Default::default() });
        assert_eq!(names(&got), ["best", "better", "good"]);
        assert!(got.iter().all(|w| w.1 == 1.0), "the score sent out stays in 0..1: {got:?}");
    }

    #[test]
    fn every_signal_adds_its_weight() {
        let work = ScoredNft {
            nft_id: "w".into(),
            token_id: TokenId::from(1u64),
            contract_address: "0xc".into(),
            score: 0.0,
            reason: RecommendationReason::Discovery,
            contract_type: "art".into(),
            creator_address: "ana".into(),
            tags: vec!["jazz".into(), "night".into()].into(),
        };
        let lift = |s: Signals| s.lift(&work);
        let near = |a: f32, b: f32| assert!((a - b).abs() < 1e-6, "{a} != {b}");
        near(lift(Signals::default()), 0.0);
        near(lift(Signals { friends: map(&[("w", 0.3)]), ..Default::default() }), 0.3);
        // the best matching tag counts, not the sum of them
        near(lift(Signals { topics: map(&[("jazz", 10.0), ("night", 4.0)]), ..Default::default() }), 0.15);
        near(lift(Signals { styles: map(&[("night", 0.5)]), ..Default::default() }), 0.05);
        near(lift(Signals { genres: map(&[("jazz", 1.0)]), ..Default::default() }), 0.10);
        // a session adds at most 0.125, whatever it holds
        near(lift(Signals { session_tags: map(&[("jazz", 0.2)]), ..Default::default() }), 0.05);
        near(lift(Signals { session_creators: map(&[("ana", 1.0)]), ..Default::default() }), 0.0625);
        let all = Signals {
            session_tags: map(&[("jazz", 1.0), ("night", 1.0)]),
            session_creators: map(&[("ana", 1.0)]),
            ..Default::default()
        };
        near(lift(all), 0.125);
        near(lift(Signals { friends: map(&[("other", 0.3)]), topics: map(&[("rock", 9.0)]), ..Default::default() }), 0.0);
    }
}
