//! The numbers this service shares with the Next.js app (and the shape rules the app's closed lists must satisfy), each named ONCE here.
//!
//! `api/route_policy.rs` writes them, with the `ROUTES` table, into `contract/route_manifest.json`; the app keeps a byte copy of that file and tests its own constants and
//! proxy allowlist against it. Change a value here and that test fails until the manifest is regenerated and the app's side is changed with it, on purpose.

/// Genre slugs accepted by the `?genre_slugs=` feed query param and by `POST /api/v1/genre-preferences/{addr}` (and returned by the GET): the app's per-request cap.
pub(crate) const MAX_GENRE_SLUGS: usize = 30;

/// Longest single genre slug (kebab-case), in bytes. Also the cap on a companion style tag, which uses the same rule.
pub(crate) const MAX_GENRE_SLUG_LEN: usize = 32;

/// A listen shorter than this is a skip, not a signal: the request is a 400. 30s is Spotify's royalty threshold.
pub(crate) const MIN_LISTEN_MS: i64 = 30_000;

/// Longest companion-signal `time_context`, in bytes. The accepted charset is `[a-z0-9_-]` (see `is_safe_time_context`); the app only sends its closed list.
pub(crate) const TIME_CONTEXT_MAX_LEN: usize = 32;
