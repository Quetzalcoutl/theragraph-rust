//! ONE definition of "a valid genre slug" for the HTTP edge.
//!
//! The shape is `sanitize_genre_slug`'s output: kebab-case `[a-z0-9-]`, at most
//! `MAX_GENRE_SLUG_LEN` (32) bytes. Everything that takes slugs goes through this module:
//!   * the POST body (`parse_body`): STRICT, the frontend's taxonomy already emits canonical
//!     slugs, so anything else is a contract mismatch and is a 400;
//!   * the GET `?genre_slugs=` query (`parse_query`): LENIENT, a person's hand-typed text is
//!     normalised through the shared sanitiser (`Deep House` -> `deep-house`) instead of rejected;
//!   * the graph writers re-sanitise with the same `sanitize_genre_slug` (`GenreSlug::sanitize`).

use super::{MAX_GENRE_SLUGS, MAX_GENRE_SLUG_LEN};
use crate::recommendation::schema_consts::sanitize_genre_slug;

/// A slug already in canonical form (what the POST body must contain): 1..=32 bytes of `[a-z0-9-]`.
pub(crate) fn is_canonical(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_GENRE_SLUG_LEN
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// POST body: at most `MAX_GENRE_SLUGS` slugs, each canonical. `Err(())` -> 400.
pub(crate) fn parse_body(slugs: &[String]) -> Result<(), ()> {
    if slugs.len() > MAX_GENRE_SLUGS || !slugs.iter().all(|s| is_canonical(s)) {
        return Err(());
    }
    Ok(())
}

/// GET query: comma-separated, trimmed, empty segments dropped. More than `MAX_GENRE_SLUGS`
/// non-empty segments -> `Err(())` (400). Each segment is normalised through the shared
/// sanitiser; a segment that sanitises to nothing (`!!!`) is dropped.
pub(crate) fn parse_query(raw: &str) -> Result<Vec<String>, ()> {
    let segments: Vec<&str> = raw.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if segments.len() > MAX_GENRE_SLUGS {
        return Err(());
    }
    Ok(segments.into_iter().filter_map(sanitize_genre_slug).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(xs: &[&str]) -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn canonical_table() {
        for ok in ["deep-house", "a", "trance2", "0", "-a", "--", &"x".repeat(32)] {
            assert!(is_canonical(ok), "{ok:?}");
        }
        for no in ["", "Deep-House", "deep house", "r&b", "a_b", "é", &"x".repeat(33), "a\"b"] {
            assert!(!is_canonical(no), "{no:?}");
        }
    }

    #[test]
    fn body_is_strict_and_capped() {
        assert!(parse_body(&v(&["deep-house", "uk-garage"])).is_ok());
        assert!(parse_body(&[]).is_ok());
        assert!(parse_body(&v(&["Deep-House"])).is_err());
        assert!(parse_body(&v(&[""])).is_err());
        let many: Vec<String> = (0..=MAX_GENRE_SLUGS).map(|i| format!("g{i}")).collect();
        assert!(parse_body(&many).is_err());
    }

    #[test]
    fn query_normalises_instead_of_rejecting() {
        assert_eq!(parse_query("Deep House, R&B ,,UK-Garage").unwrap(), v(&["deep-house", "r-b", "uk-garage"]));
        assert_eq!(parse_query("a\"b,!!!").unwrap(), v(&["ab"]));
        assert_eq!(parse_query(&"x".repeat(40)).unwrap(), vec!["x".repeat(32)]);
        assert!(parse_query("").unwrap().is_empty());
    }

    /// Whatever the query path hands on is a body-valid slug: the two paths share one rule.
    #[test]
    fn everything_the_query_yields_passes_the_body_rule() {
        for raw in ["Deep House", "R&B", "lo_fi/chill", "  -techno- ", "é", "UK   garage---grime", "a\"; DROP"] {
            let got = parse_query(raw).unwrap();
            assert!(parse_body(&got).is_ok(), "{raw:?} -> {got:?}");
        }
    }
}
