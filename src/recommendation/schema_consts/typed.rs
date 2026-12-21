//! Validated newtypes for every value that is interpolated into an nGQL string.
//!
//! The only way to obtain one of these is through the validators in
//! `schema_consts` (`is_safe_address`, `is_safe_post_vid_id`, `is_safe_id`,
//! `sanitize_genre_slug`, `resolve_time_context`, ...). The statement builders
//! in `graph_client::nql` accept ONLY these types, so a value that never went
//! through its validator cannot reach a statement.
//!
//! # The rule for code that still builds nGQL by hand
//! `vid_user` / `vid_post` / `ensure_*_vertex_nql` still take `&str` because the
//! un-migrated sites (see `graph_client::nql` module docs) pass raw input. A
//! raw `&str` must be validated by the matching validator IMMEDIATELY before it
//! is interpolated, and new code should not hand-build statements at all: add a
//! builder to `graph_client::nql` instead. `vid_genre` has no raw form any more.
//! The migrated files are held to this by `migrated_files_have_no_raw_vid_calls`.

use crate::address::EthAddress;

use super::{
    is_safe_address, is_safe_id, is_safe_post_vid_id, resolve_time_context, sanitize_genre_slug,
    vid_genre, vid_post, vid_user,
};

/// A lowercase `0x` + 40 hex user address (the user VID is `user:{addr}`). It is an
/// `EthAddress` (`crate::address`): the rule is written there once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidAddr(EthAddress);

impl ValidAddr {
    /// Lowercase first, then validate (EIP-55 checksummed input is accepted).
    /// This is what the REST-path writers have always done.
    pub(crate) fn normalizing(raw: &str) -> Option<Self> {
        raw.parse::<EthAddress>().ok().map(Self)
    }

    /// Validate as-is: mixed case is REJECTED. This is what the Kafka-path
    /// `graph_sync` writers have always done.
    #[allow(dead_code)] // used by event_processor::graph_sync, which only the bin crate compiles
    pub(crate) fn strict(raw: &str) -> Option<Self> {
        EthAddress::canonical(raw).map(Self)
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// `user:{addr}`
    pub(crate) fn vid(&self) -> String {
        vid_user(self.0.as_str())
    }
}

/// A post/NFT id that is safe inside a `post:{id}` VID and a string literal.
/// Keeps the id as given: the vertex `id` property is the raw id, the VID is
/// `vid_post(raw)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PostId(String);

impl PostId {
    /// The standard rule: `is_safe_post_vid_id` (no `:`, at most 59 chars).
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        is_safe_post_vid_id(raw).then(|| Self(raw.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// `post:{id}` (idempotent on an existing `post:` prefix).
    pub(crate) fn vid(&self) -> String {
        vid_post(&self.0)
    }
}

/// An event / transaction id that is safe inside a string literal (`is_safe_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventId(String);

impl EventId {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        is_safe_id(raw).then(|| Self(raw.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A sanitised kebab-case genre slug (`sanitize_genre_slug`). Infallible to
/// embed; `sanitize` returns `None` for input that normalises to nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GenreSlug(String);

impl GenreSlug {
    pub(crate) fn sanitize(raw: &str) -> Option<Self> {
        sanitize_genre_slug(raw).map(Self)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// `genre:{slug}`
    pub(crate) fn vid(&self) -> String {
        vid_genre(self)
    }
}

/// A companion-signal `time_context` safe inside a string literal.
/// Empty input resolves to "anytime" (`resolve_time_context`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimeContext(String);

impl TimeContext {
    pub(crate) fn resolve(raw: &str) -> Option<Self> {
        resolve_time_context(raw).map(|v| Self(v.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A companion style tag reduced to `[alphanumeric|-]`, 1..=32 bytes, for the
/// `style:{tag}` VID. This is the filter `write_companion_preference_edges`
/// has always applied inline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StyleTag(String);

impl StyleTag {
    pub(crate) fn sanitize(raw: &str) -> Option<Self> {
        let safe: String = raw.chars().filter(|c| c.is_alphanumeric() || *c == '-').collect();
        if safe.is_empty() || safe.len() > crate::contract::MAX_GENRE_SLUG_LEN {
            return None;
        }
        Some(Self(safe))
    }

    /// `style:{tag}`
    pub(crate) fn vid(&self) -> String {
        format!("style:{}", self.0)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Comment text reduced to alphanumerics and spaces, at most 120 chars: nothing
/// that can break out of an nGQL string literal survives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommentPreview(String);

impl CommentPreview {
    pub(crate) fn sanitize(raw: &str) -> Self {
        Self(raw.chars().filter(|c| c.is_alphanumeric() || *c == ' ').take(120).collect())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A reaction type safe inside a string literal (`is_safe_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReactionType(String);

impl ReactionType {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        is_safe_id(raw).then(|| Self(raw.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// The fixed reaction the Kafka-path `sync_like` writes.
    #[allow(dead_code)] // bin crate only (event_processor::graph_sync)
    pub(crate) fn like() -> Self {
        Self("like".to_string())
    }

    /// The fixed reaction the Kafka-path `sync_purchase` writes on the `likes` edge.
    #[allow(dead_code)] // bin crate only
    pub(crate) fn purchase() -> Self {
        Self("purchase".to_string())
    }
}

/// A vertex id READ BACK from the graph (e.g. the src/dst of a LOOKUP row), re-validated
/// against the id shapes our writers produce before it may be written into a statement:
///
/// - `user:{addr}`   (`is_safe_address`: lowercase `0x` + 40)
/// - `post:{id}`     (`is_safe_id` charset: `[A-Za-z0-9_:-]`, non-empty)
/// - `genre:{slug}`  (ASCII alphanumerics and `-`, 1..=32)
/// - `style:{tag}`   (ASCII alphanumerics and `-`, 1..=32)
///
/// and at most `VID_MAX_LEN` bytes. Anything else (a quote, a `;`, a space, an unknown
/// prefix) is `None`: such a row was not written by us and is never fed back into nGQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphVid(String);

impl GraphVid {
    pub(crate) fn parse(vid: &str) -> Option<Self> {
        if vid.len() > super::VID_MAX_LEN {
            return None;
        }
        let slug_like = |t: &str| {
            (1..=32).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        let ok = if let Some(addr) = vid.strip_prefix("user:") {
            is_safe_address(addr)
        } else if let Some(id) = vid.strip_prefix("post:") {
            !id.is_empty() && is_safe_id(id)
        } else if let Some(g) = vid.strip_prefix("genre:") {
            slug_like(g)
        } else if let Some(t) = vid.strip_prefix("style:") {
            slug_like(t)
        } else {
            false
        };
        ok.then(|| Self(vid.to_string()))
    }

    /// One console table cell: the VID wrapped in exactly one pair of double quotes (`"user:0x..."`).
    pub(crate) fn parse_console_cell(cell: &str) -> Option<Self> {
        Self::parse(cell.strip_prefix('"')?.strip_suffix('"')?)
    }

    /// Like `parse_console_cell`, for the destination of a person's TASTE edge (`style_preference` /
    /// `genre_preference`) being erased. Same as `parse` except that a `style:` tag may hold any
    /// alphanumeric character, because that is exactly what `StyleTag::sanitize` lets the companion
    /// write (a tag like `café` exists in the graph). A tag is accepted only when sanitising it changes
    /// nothing, so no quote, `;`, space or backslash can pass.
    pub(crate) fn parse_taste_cell(cell: &str) -> Option<Self> {
        let vid = cell.strip_prefix('"')?.strip_suffix('"')?;
        if let Some(tag) = vid.strip_prefix("style:") {
            let intact = StyleTag::sanitize(tag).is_some_and(|t| t.as_str() == tag);
            return (intact && vid.len() <= super::VID_MAX_LEN).then(|| Self(vid.to_string()));
        }
        Self::parse(vid)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// One edge `src -> dst @ rank` read back from a LOOKUP, endpoints already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EdgeKey {
    pub(crate) src: GraphVid,
    pub(crate) dst: GraphVid,
    pub(crate) rank: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_ADDR: &str = "0xab5801a7d398351b8be11c439e05c5b3259aec9b";

    /// Everything `is_safe_address` rejects (after the normalising step, for `normalizing`).
    fn hostile_addresses() -> Vec<String> {
        vec![
            "".into(), "0x".into(), "0xabc".into(),
            "ab5801a7d398351b8be11c439e05c5b3259aec9b".into(),          // no 0x
            "0xab5801a7d398351b8be11c439e05c5b3259aec9".into(),          // 41 chars
            "0xab5801a7d398351b8be11c439e05c5b3259aec9bb".into(),        // 43 chars
            "0xzb5801a7d398351b8be11c439e05c5b3259aec9b".into(),         // non-hex letter
            "0xab5801a7d398351b8be11c439e05c5b3259aec9\"".into(),        // quote
            "0xab5801a7d398351b8be11c439e05c5b3259aec9\\".into(),        // backslash
            "0xab5801a7d398351b8be11c439e05c5b3259aec9\n".into(),        // newline
            "0xab5801a7d398351b8be11c439e05c5b3259aec9;".into(),
            "0xab5801a7d398351b8be11c439e05c5b3259aec\u{e9}".into(),     // non-ASCII
            "x\"; DROP SPACE theragraph; --".into(),
        ]
    }

    #[test]
    fn valid_addr_accepts_a_good_address_and_builds_the_vid() {
        let a = ValidAddr::strict(GOOD_ADDR).unwrap();
        assert_eq!(a.as_str(), GOOD_ADDR);
        assert_eq!(a.vid(), format!("user:{GOOD_ADDR}"));
        assert_eq!(ValidAddr::normalizing(GOOD_ADDR), Some(a));
    }

    #[test]
    fn valid_addr_strict_rejects_checksummed_but_normalizing_accepts_it() {
        let mixed = "0xAb5801a7D398351b8bE11C439e05C5B3259aeC9B";
        assert!(ValidAddr::strict(mixed).is_none());
        assert_eq!(ValidAddr::normalizing(mixed).unwrap().as_str(), GOOD_ADDR);
    }

    #[test]
    fn valid_addr_rejects_every_hostile_address() {
        for bad in hostile_addresses() {
            assert!(ValidAddr::strict(&bad).is_none(), "strict accepted {bad:?}");
            assert!(ValidAddr::normalizing(&bad).is_none(), "normalizing accepted {bad:?}");
        }
    }

    fn hostile_ids() -> Vec<String> {
        vec![
            "a\"b".into(), "a'b".into(), "a\\b".into(), "a\nb".into(), "a;b".into(), "a b".into(),
            "x\"; DROP SPACE theragraph; --".into(), "caf\u{e9}".into(), "a`b".into(), "a,b".into(),
        ]
    }

    #[test]
    fn post_id_standard_rejects_every_hostile_value() {
        let mut bad = hostile_ids();
        bad.extend(["post:abc".into(), "user:0xabc".into(), "a:b".into(), "a".repeat(60)]);
        for b in bad {
            assert!(PostId::parse(&b).is_none(), "accepted {b:?}");
        }
        let ok = PostId::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
        assert_eq!(ok.vid(), "post:550e8400-e29b-41d4-a716-446655440000");
        assert!(PostId::parse(&"a".repeat(59)).is_some());
    }

    /// The only post id `write_vid_watch_edge` receives is the interaction's `nft_id`, which the API
    /// parses as a UUID (`validate_interaction`) before dispatch. Its event id is
    /// `fw:{user}:{nft_id}` (`dispatch_graph_interaction`): `EventId` already bounds that at 128.
    #[test]
    fn the_vid_watch_post_and_event_ids_our_producer_emits_are_accepted() {
        let nft = "550e8400-e29b-41d4-a716-446655440000";
        assert!(PostId::parse(nft).is_some());
        // a UUID in any other spelling that still parses as one (simple form) passes too
        assert!(PostId::parse("550e8400e29b41d4a716446655440000").is_some());
        let event = format!("fw:{GOOD_ADDR}:{nft}");
        assert_eq!(event.len(), 3 + 42 + 1 + 36);
        assert!(EventId::parse(&event).is_some());
        // the longest id the API lets through (`MAX_NFT_ID_LEN` 128 bounds the text, the UUID parse is
        // stricter) still keeps the event id under the 128 `EventId` cap for every UUID spelling
        assert!(3 + 42 + 1 + 45 <= 128, "urn:uuid: spelling");
    }

    #[test]
    fn event_id_and_reaction_type_reject_every_hostile_value() {
        for b in hostile_ids() {
            assert!(EventId::parse(&b).is_none(), "event accepted {b:?}");
            assert!(ReactionType::parse(&b).is_none(), "reaction accepted {b:?}");
        }
        assert!(EventId::parse(&"a".repeat(129)).is_none());
        assert_eq!(EventId::parse("0xdead-beef_1:2").unwrap().as_str(), "0xdead-beef_1:2");
        assert_eq!(ReactionType::parse("love").unwrap().as_str(), "love");
    }

    #[test]
    fn genre_slug_sanitises_and_builds_the_vid() {
        assert_eq!(GenreSlug::sanitize("Deep House").unwrap().vid(), "genre:deep-house");
        for junk in ["", "!!!", "   ", "\"\"", ";;"] {
            assert!(GenreSlug::sanitize(junk).is_none(), "{junk:?}");
        }
        let s = GenreSlug::sanitize("Deep House\"; DROP").unwrap();
        assert_eq!(s.as_str(), "deep-house-drop");
        assert!(GenreSlug::sanitize(&"a-".repeat(40)).unwrap().as_str().len() <= 32);
    }

    #[test]
    fn time_context_rejects_every_hostile_value_and_defaults_empty() {
        let long = "a".repeat(33);
        for v in [
            "morning\\", "mor\\ning", "mor\"ning", "morning\n", "a;b", "x\"; DROP SPACE theragraph; --",
            "ma\u{f1}ana", "\u{591c}", "Morning", "a b", long.as_str(),
        ] {
            assert!(TimeContext::resolve(v).is_none(), "{v:?}");
        }
        assert_eq!(TimeContext::resolve("").unwrap().as_str(), "anytime");
        assert_eq!(TimeContext::resolve("late_night").unwrap().as_str(), "late_night");
    }

    #[test]
    fn style_tag_keeps_only_safe_characters_and_the_32_byte_cap() {
        assert_eq!(StyleTag::sanitize("ch\"ill; --").unwrap().vid(), "style:chill--");
        assert!(StyleTag::sanitize("\"\";").is_none());
        assert!(StyleTag::sanitize("").is_none());
        assert!(StyleTag::sanitize(&"a".repeat(33)).is_none());
        assert!(StyleTag::sanitize(&"a".repeat(32)).is_some());
    }

    #[test]
    fn comment_preview_strips_everything_that_could_break_a_literal() {
        assert_eq!(CommentPreview::sanitize("nice \"post\"; DROP\\ \n!").as_str(), "nice post DROP ");
        assert_eq!(CommentPreview::sanitize(&"a".repeat(200)).as_str().len(), 120);
    }

    #[test]
    fn graph_vid_accepts_the_shapes_our_writers_produce() {
        for ok in [
            format!("user:{GOOD_ADDR}"), "post:550e8400-e29b-41d4-a716-446655440000".into(),
            "post:a:b".into(), "genre:deep-house".into(), "genre:7".into(), "style:chill".into(),
        ] {
            assert_eq!(GraphVid::parse(&ok).unwrap().as_str(), ok);
            assert!(GraphVid::parse_console_cell(&format!("\"{ok}\"")).is_some(), "{ok}");
        }
    }

    #[test]
    fn graph_vid_rejects_hostile_and_unknown_shapes() {
        for bad in [
            "", "user:", "post:", "genre:", "usr:x\" ; DROP SPACE theragraph; --", "user:0xabc",
            "user:0xAb5801a7d398351b8be11c439e05c5b3259aec9b", "post:a\"b", "post:a b", "post:a;b",
            "post:a\\b", "post:x\" -> \"y", "genre:a b", "genre:a;b", "style:a\"b", "other:abc",
            "abc", "post:caf\u{e9}",
        ] {
            assert!(GraphVid::parse(bad).is_none(), "accepted {bad:?}");
        }
        assert!(GraphVid::parse(&format!("post:{}", "a".repeat(60))).is_none(), "over VID_MAX_LEN");
        // console cells need exactly one surrounding quote pair
        for bad in ["user:0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "\"post:a", "post:a\"", "\"\"post:a\"\""] {
            assert!(GraphVid::parse_console_cell(bad).is_none(), "accepted {bad:?}");
        }
    }
}
