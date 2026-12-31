//! Re-export shim — keeps existing `super::features::X` call paths working.
//!
//! Types and the tag rule live in `feature_extractor`; Postgres persistence in `feature_store`.
pub(crate) use super::feature_extractor::genre_slugs;
pub use super::feature_extractor::{NftFeatures, ScoringFeatures};
pub use super::feature_store::{
    fill_features, get_features_batch, update_engagement_scores, update_trending_scores,
};
