//! What one feed request asks for. The viewer, the content type and the genres together decide what is retrieved
//! (`RecommendationEngine::candidate_pool`), under which slot the ranked list is cached, and which genre pool is shared.

use anyhow::{anyhow, Result};

use crate::recommendation::cache::{feed_slot, genre_feed_type};
use crate::recommendation::schema_consts::{FEED_TYPE_ENHANCED, FEED_TYPE_PERSONALIZED};
use crate::recommendation::types::ContentType;

#[derive(Debug, Clone, Copy)]
pub(super) struct FeedRequest<'a> {
    pub(super) content_type: Option<ContentType>,
    pub(super) genres: &'a [String],
    feed_type: &'static str,
}

impl<'a> FeedRequest<'a> {
    /// The enhanced feed (no genres): For You, discover and trending.
    pub(super) fn enhanced(contract_type: Option<&str>) -> Result<Self> {
        Ok(Self { content_type: parse_content_type(contract_type)?, genres: &[], feed_type: FEED_TYPE_ENHANCED })
    }

    /// The recommendations feed, optionally narrowed to genres.
    pub(super) fn personalized(contract_type: Option<&str>, genres: &'a [String]) -> Result<Self> {
        Ok(Self { content_type: parse_content_type(contract_type)?, genres, feed_type: FEED_TYPE_PERSONALIZED })
    }

    /// The content type as SQL spells it.
    pub(super) fn contract_type(&self) -> Option<&'static str> {
        self.content_type.map(|ct| ct.as_str())
    }

    /// Where the ranked list for this request is cached: the genre hash in place of the feed type when genres were
    /// asked for, then the content type when one was named.
    pub(super) fn slot(&self) -> String {
        if self.genres.is_empty() {
            feed_slot(self.feed_type, self.content_type)
        } else {
            feed_slot(&genre_feed_type(self.genres), self.content_type)
        }
    }
}

/// `None` stays "every type"; a type this service does not know is refused, never read as "every type".
pub(super) fn parse_content_type(contract_type: Option<&str>) -> Result<Option<ContentType>> {
    contract_type
        .map(|raw| ContentType::from_str(raw).ok_or_else(|| anyhow!("Invalid contract_type: {raw}")))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_and_genres_each_change_the_slot() {
        let house = vec!["deep-house".to_string()];
        let slots = [
            FeedRequest::enhanced(None).unwrap().slot(),
            FeedRequest::enhanced(Some("art")).unwrap().slot(),
            FeedRequest::enhanced(Some("music")).unwrap().slot(),
            FeedRequest::personalized(None, &[]).unwrap().slot(),
            FeedRequest::personalized(Some("music"), &[]).unwrap().slot(),
            FeedRequest::personalized(Some("music"), &house).unwrap().slot(),
            FeedRequest::personalized(Some("vid"), &house).unwrap().slot(),
        ];
        let unique: std::collections::HashSet<&String> = slots.iter().collect();
        assert_eq!(unique.len(), slots.len(), "{slots:?}");
        assert_eq!(slots[2], "enhanced:music");
        assert!(slots.iter().all(|s| s.len() <= 20), "recommendation_cache.feed_type is VARCHAR(20): {slots:?}");
    }

    #[test]
    fn casing_is_one_slot_and_an_unknown_type_is_refused() {
        assert_eq!(FeedRequest::enhanced(Some("MUSIC")).unwrap().slot(), "enhanced:music");
        assert!(FeedRequest::enhanced(Some("film")).is_err());
    }
}
