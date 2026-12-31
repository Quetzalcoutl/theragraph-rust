//! What the ranker knows about a work: the feature types and the rule that turns a work's genres into tags. No I/O:
//! `feature_store` reads and writes the rows.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::schema_consts::sanitize_genre_slug;
use super::tag_interner::intern_tag;
use crate::token_id::TokenId;

/// Extracted features from an NFT.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NftFeatures {
    pub nft_id: String,
    pub contract_address: String,
    /// Marketplace token id: a canonical decimal uint256, never an integer
    /// (ticket 037; see `crate::token_id`). Serialises as a JSON string.
    pub token_id: TokenId,
    pub tags: Vec<String>,
    pub primary_color: Option<String>,
    pub style: Option<String>,
    pub mood: Option<String>,
    /// Not used by scoring: genres reach it through `tags` (see [`genre_slugs`]).
    pub genre: Option<String>,
    pub engagement_score: f32,
    pub trending_score: f32,
    pub quality_score: f32,
}

/// Scoring-only projection of `NftFeatures`.
///
/// Passed into the hot scoring path (rayon parallel loop) instead of the full
/// `NftFeatures` so we serialize 4 fields to Redis rather than 11. Identity
/// and metadata fields are only needed for persistence and candidate enrichment.
///
/// Tags use `Arc<str>` (16 bytes) instead of `String` (24 bytes) — tags are
/// immutable after extraction, so the capacity field is wasted. At avg 8 tags
/// × 500 scored NFTs per feed this saves ~32KB of heap metadata per feed cycle.
/// `Arc` (not `Box`) because tags are drawn from a mostly-small, highly
/// repeated vocabulary (art styles, music genres, moods, hashtags): `intern_tag` shares
/// one allocation across every NFT carrying the same tag rather than each
/// holding its own copy of the same 3-8 bytes. See `tag_interner` module docs.
///
/// The outer container is `Box<[Arc<str>]>` rather than `Vec<Arc<str>>` for the
/// same reason (Cloudflare 1.1.1.1 DNS cache pattern): this list is never
/// pushed/extended after `From<&NftFeatures>` builds it, so the Vec capacity
/// field (8 bytes) is dead weight — Box<[T]> allocates exactly len, no slack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringFeatures {
    pub tags: Box<[Arc<str>]>,
    pub engagement_score: f32,
    pub trending_score: f32,
    pub quality_score: f32,
}

impl From<&NftFeatures> for ScoringFeatures {
    fn from(f: &NftFeatures) -> Self {
        Self {
            tags: f.tags.iter().map(|s| intern_tag(s.as_str())).collect(),
            engagement_score: f.engagement_score,
            trending_score: f.trending_score,
            quality_score: f.quality_score,
        }
    }
}

// ── Tags ──────────────────────────────────────────────────────────────────────

/// The most tags a work carries in `nft_features`.
const MAX_TAGS: usize = 10;

/// A work's tags: its `genre` and `genres` (the indexer puts the creator's genres, styles and hashtags there) as
/// deduplicated kebab-case slugs. Learning (`user_interactions.nft_tags`) and matching (`nft_features.tags`) both take
/// them from here, because the array overlap between the two only meets on the same spelling.
pub(crate) fn genre_slugs(genre: Option<&str>, genres: &[String]) -> Vec<String> {
    let mut slugs: Vec<String> = Vec::new();
    for raw in genre.into_iter().chain(genres.iter().map(String::as_str)) {
        if let Some(slug) = sanitize_genre_slug(raw) {
            if !slugs.contains(&slug) {
                slugs.push(slug);
            }
        }
    }
    slugs
}

/// [`genre_slugs`], as many as a feature row holds.
pub(crate) fn feature_tags(genre: Option<&str>, genres: &[String]) -> Vec<String> {
    let mut tags = genre_slugs(genre, genres);
    tags.truncate(MAX_TAGS);
    tags
}

#[cfg(test)]
mod tests;
