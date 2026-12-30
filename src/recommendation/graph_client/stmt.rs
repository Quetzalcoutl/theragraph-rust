//! `Stmt`: an nGQL statement that is allowed to reach the graph.
//!
//! The field is private and there is no `From<&str>` / `From<String>`. A `Stmt` is made by
//!   1. the typed builders in `nql` / `nql_read` (via the crate-internal `Stmt::built`,
//!      which nothing outside `graph_client` can even name; `migrated_files_have_no_raw_vid_calls`
//!      also forbids calling it from any file but those builders),
//!   2. `Stmt::constant(&'static str)`: a string literal baked into the binary can carry no
//!      runtime input, so it is safe by construction (health probes, tests),
//!   3. `Stmt::from_dlq_row(&str)`: replaying a statement OUR builders produced earlier and the
//!      DLQ stored; it is re-validated against the shapes the builders emit (see below).
//!
//! Executing anything (`GraphClient::execute_*`, `GraphTraversal::write_stmt`,
//! `GraphTransport::execute`) takes a `&Stmt`, so a hand-built string cannot be run.

use std::fmt;
use std::ops::Deref;

use crate::recommendation::schema_consts::SPACE_THERAGRAPH;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt(String);

impl Stmt {
    /// The builders' constructor. `pub(super)` = visible inside `graph_client` only.
    ///
    /// The builders lay long statements out over several lines, but the console runs every LINE
    /// it reads as a statement of its own. So this is where one statement becomes one line.
    pub(super) fn built(text: String) -> Self {
        Self(one_line_per_statement(&text))
    }

    /// A statement that is a compile-time literal (no interpolation possible).
    pub fn constant(text: &'static str) -> Self {
        Self(text.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Re-admit a statement text the DLQ stored (`nebula_write_failures.query_preview`).
    ///
    /// The text must have the shape `GraphClient::execute_write_or_dlq` callers produce
    /// (derived from the goldens in `graph_client/tests.rs`):
    ///
    /// ```text
    /// USE theragraph;\n
    /// [INSERT VERTEX IF NOT EXISTS user(...) VALUES ...;]      0..=2 vertex ensures (user / post)
    /// [INSERT VERTEX IF NOT EXISTS post(...) VALUES ...;]
    /// <exactly one of: INSERT EDGE | INSERT EDGE IF NOT EXISTS | UPSERT EDGE ON | DELETE EDGE> ...;
    /// ```
    ///
    /// with every statement `;`-terminated, `;` appearing only as that terminator (never inside a
    /// string literal the builders emit), double quotes balanced (a text the DLQ truncated at `DLQ_STORED_CHARS`
    /// characters is refused), and no backslash anywhere (builders emit sanitised literals, so an
    /// escape can only come from something else).
    pub fn from_dlq_row(stored: &str) -> Result<Self, DlqRejected> {
        validate_dlq_text(stored)?;
        // Rows stored before statements were framed one per line may still be multi-line.
        Ok(Self::built(stored.to_string()))
    }
}

/// Join every line break (and the indentation after it) that is not right after a `;` into one
/// space. Breaks between statements stay, and so does everything inside a string literal except
/// a line break, which would cut the statement in two. The builders never emit a backslash, so a
/// double quote always opens or closes a literal.
fn one_line_per_statement(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_str = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\r' if in_str => out.push(' '),
            '\n' | '\r' => {
                let between_statements = out.trim_end().is_empty() || out.trim_end().ends_with(';');
                if between_statements {
                    out.push(c);
                } else {
                    while chars.next_if(|n| n.is_whitespace()).is_some() {}
                    if !out.ends_with(' ') {
                        out.push(' ');
                    }
                }
            }
            _ => {
                if c == '"' {
                    in_str = !in_str;
                }
                out.push(c);
            }
        }
    }
    out
}

impl Deref for Stmt {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Stmt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for Stmt {
    fn eq(&self, other: &str) -> bool { self.0 == other }
}
impl PartialEq<&str> for Stmt {
    fn eq(&self, other: &&str) -> bool { self.0 == *other }
}
impl PartialEq<String> for Stmt {
    fn eq(&self, other: &String) -> bool { &self.0 == other }
}

/// Why a stored DLQ statement was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DlqRejected {
    /// Does not start with `USE theragraph;\n`.
    NoSpacePreamble,
    /// A backslash anywhere in the text.
    Backslash,
    /// An odd number of double quotes, or text after the last `;`: cut off (the DLQ keeps `DLQ_STORED_CHARS`).
    Truncated,
    /// A `;` split produced a statement that is not one of the allowed shapes.
    UnknownStatement(String),
    /// More or fewer statements than `[ensure]{0,2} + one edge write`.
    WrongStatementCount(usize),
}

impl fmt::Display for DlqRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSpacePreamble => write!(f, "missing `USE {SPACE_THERAGRAPH};` preamble"),
            Self::Backslash => write!(f, "contains a backslash"),
            Self::Truncated => write!(f, "truncated or unterminated statement"),
            Self::UnknownStatement(head) => write!(f, "unexpected statement starting {head:?}"),
            Self::WrongStatementCount(n) => write!(f, "{n} statements; expected 1..=3 after USE"),
        }
    }
}

const ENSURE_HEADS: [&str; 2] = [
    "INSERT VERTEX IF NOT EXISTS user(",
    "INSERT VERTEX IF NOT EXISTS post(",
];
const WRITE_HEADS: [&str; 4] = [
    "INSERT EDGE IF NOT EXISTS ",
    "INSERT EDGE ",
    "UPSERT EDGE ON ",
    "DELETE EDGE ",
];

fn validate_dlq_text(stored: &str) -> Result<(), DlqRejected> {
    let preamble = format!("USE {SPACE_THERAGRAPH};\n");
    let Some(body) = stored.strip_prefix(preamble.as_str()) else {
        return Err(DlqRejected::NoSpacePreamble);
    };
    if body.contains('\\') {
        return Err(DlqRejected::Backslash);
    }
    // Split on `;` outside double-quoted literals.
    let mut statements: Vec<&str> = Vec::new();
    let (mut in_str, mut start) = (false, 0usize);
    for (i, c) in body.char_indices() {
        match c {
            '"' => in_str = !in_str,
            ';' if !in_str => {
                statements.push(body[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if in_str || !body[start..].trim().is_empty() {
        return Err(DlqRejected::Truncated);
    }
    if statements.is_empty() || statements.len() > 3 {
        return Err(DlqRejected::WrongStatementCount(statements.len()));
    }
    let (write, ensures) = statements.split_last().expect("non-empty");
    for s in ensures {
        if !ENSURE_HEADS.iter().any(|h| s.starts_with(h)) {
            return Err(DlqRejected::UnknownStatement(s.chars().take(24).collect()));
        }
    }
    if !WRITE_HEADS.iter().any(|h| write.starts_with(h)) {
        return Err(DlqRejected::UnknownStatement(write.chars().take(24).collect()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recommendation::graph_client::nql;
    use crate::recommendation::schema_consts::{EventId, GenreSlug, PostId, ReactionType, ValidAddr};

    const A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PRE: &str = "USE theragraph;\n";

    #[test]
    fn every_statement_the_dlq_writers_emit_is_accepted() {
        let (a, b) = (ValidAddr::strict(A).unwrap(), ValidAddr::strict(B).unwrap());
        let post = PostId::parse("post-1").unwrap();
        let ev = EventId::parse("e1").unwrap();
        let slugs: Vec<GenreSlug> = ["a-house", "b-house"].iter().map(|s| GenreSlug::sanitize(s).unwrap()).collect();
        let all = [
            nql::follows((&a, false), (&b, false), &ev),
            nql::delete_follows(&a, &b),
            nql::likes((&a, false), (&post, false), &ev, &ReactionType::parse("love").unwrap(), 1.5),
            nql::bookmarked((&a, true), (&post, false), &ev),
            nql::purchases((&a, false), (&post, false), &ev),
            nql::view_event((&a, false), (&post, false), &ev, 3),
            nql::creator_affinity((&a, false), (&b, false), 3),
            nql::declared_genre_preference((&a, false), &slugs[0]),
            nql::delete_declared_genres(&a, &slugs).remove(0),
        ];
        for q in all {
            assert!(Stmt::from_dlq_row(&q).is_ok(), "rejected our own statement: {q}");
        }
    }

    #[test]
    fn a_statement_is_one_line_and_statements_stay_apart() {
        let one = |t: &str| Stmt::built(t.to_string()).to_string();
        assert_eq!(one("USE s;\nGO FROM \"a\" OVER e\n  YIELD dst(edge) AS d\n| LIMIT 5;"), "USE s;\nGO FROM \"a\" OVER e YIELD dst(edge) AS d | LIMIT 5;");
        // several statements, empty lines and a trailing newline are left alone
        assert_eq!(one("USE s;\n\n\nDELETE EDGE e \"a\" -> \"b\";\n"), "USE s;\n\n\nDELETE EDGE e \"a\" -> \"b\";\n");
        // inside a literal: spacing is kept, and neither a `;` nor a line break splits the statement
        assert_eq!(one("INSERT EDGE c(t) VALUES \"a\" -> \"b\":(\"x;\n   y\");"), "INSERT EDGE c(t) VALUES \"a\" -> \"b\":(\"x;    y\");");
        // a row the DLQ stored in the old multi-line layout replays as one line
        let old = format!("{PRE}UPSERT EDGE ON view_event \"user:{A}\" -> \"post:p\"\nSET event_time = now(),\n    duration_seconds = 1;");
        assert_eq!(Stmt::from_dlq_row(&old).unwrap().lines().count(), 2);
    }

    #[test]
    fn accepted_and_rejected_table() {
        let ok = |t: &str| assert_eq!(Stmt::from_dlq_row(t).map(|_| ()), Ok(()), "{t}");
        let no = |t: &str, why: DlqRejected| assert_eq!(Stmt::from_dlq_row(t).map(|_| ()), Err(why), "{t}");
        let no_unknown = |t: &str| {
            let e = Stmt::from_dlq_row(t).map(|_| ()).expect_err(t);
            assert!(matches!(e, DlqRejected::UnknownStatement(_)), "{t} -> {e:?}");
        };

        ok(&format!("{PRE}DELETE EDGE follows \"user:{A}\" -> \"user:{B}\";"));
        ok(&format!("{PRE}\n\nINSERT EDGE IF NOT EXISTS follows(event_id, followed_at, weight) VALUES \"user:{A}\" -> \"user:{B}\":(\"e1\", now(), 1.0);"));
        ok(&format!("{PRE}INSERT VERTEX IF NOT EXISTS user(id) VALUES \"user:{A}\":(\"{A}\");UPSERT EDGE ON genre_preference \"user:{A}\" -> \"genre:7\" SET source = \"companion\";"));

        no("DELETE EDGE follows \"a\" -> \"b\";", DlqRejected::NoSpacePreamble);
        no("USE other;\nDELETE EDGE follows \"a\" -> \"b\";", DlqRejected::NoSpacePreamble);
        no(&format!("{PRE}DELETE EDGE follows \"a\\\" -> \"b\";"), DlqRejected::Backslash);
        // cut off by the DLQ's stored limit: unterminated / odd quote
        no(&format!("{PRE}DELETE EDGE follows \"user:{A}\" -> \"user:0xbb"), DlqRejected::Truncated);
        no(&format!("{PRE}DELETE EDGE follows \"user:{A}\" -> \"user:{B}\""), DlqRejected::Truncated);
        // a second statement smuggled after the write
        no_unknown(&format!("{PRE}DELETE EDGE follows \"a\" -> \"b\"; DROP SPACE theragraph;"));
        no_unknown(&format!("{PRE}DROP SPACE theragraph;"));
        // ... or before it
        no_unknown(&format!("{PRE}DROP SPACE theragraph; DELETE EDGE follows \"a\" -> \"b\";"));
        // a `;` inside a string literal is not a terminator, so this is ONE statement (and valid text)
        ok(&format!("{PRE}INSERT EDGE comments_on(c) VALUES \"a\" -> \"b\":(\"x; DROP SPACE theragraph\");"));
        // read / schema statements are not replayable writes
        no_unknown(&format!("{PRE}GO FROM \"user:{A}\" OVER follows;"));
        no_unknown(&format!("{PRE}LOOKUP ON recommended_to WHERE recommended_to.computed_at < 1;"));
        no_unknown(&format!("{PRE}UPDATE VERTEX ON post \"post:p\" SET price = 1;"));
        // shape of the count
        no(&format!("{PRE}"), DlqRejected::WrongStatementCount(0));
        let ensure = format!("INSERT VERTEX IF NOT EXISTS user(id) VALUES \"user:{A}\":(\"{A}\");");
        no(&format!("{PRE}{ensure}{ensure}{ensure}DELETE EDGE follows \"a\" -> \"b\";"), DlqRejected::WrongStatementCount(4));
        // vertex-only text: the last statement must be an edge write
        no_unknown(&format!("{PRE}{ensure}"));
    }

    /// What the DLQ keeps of a statement (`graph_dlq::insert_record`).
    fn stored(q: &Stmt) -> String {
        q.chars().take(crate::recommendation::graph_dlq::DLQ_STORED_CHARS).collect()
    }

    /// A long declared-genre delete is longer than the DLQ keeps. If its transport fails the
    /// stored text must still replay, so every stored statement must be one `from_dlq_row` accepts
    /// (a cut statement is refused as truncated and the removed favourite would stay forever).
    #[test]
    fn a_long_declared_genre_delete_is_stored_whole_in_the_dlq() {
        let a = ValidAddr::strict(A).unwrap();
        let slugs: Vec<GenreSlug> = (0..600).map(|i| GenreSlug::sanitize(&format!("genre-number-{i:03}")).unwrap()).collect();
        let stmts = nql::delete_declared_genres(&a, &slugs);
        assert!(stmts.len() > 1, "premise: 600 slugs need several statements");
        let mut edges = 0;
        for q in &stmts {
            assert_eq!(Stmt::from_dlq_row(&stored(q)).map(|_| ()), Ok(()), "stored form refused: {}", stored(q));
            assert_eq!(stored(q), q.as_str(), "stored text is cut");
            edges += q.matches("-> \"genre:").count();
        }
        assert_eq!(edges, 600);
    }

    /// Every statement `execute_write_or_dlq` can record, built from the LONGEST legitimate
    /// inputs (both vertex ensures present: nothing in the bloom filter). Each must survive the
    /// DLQ's stored limit whole, or its replay would be refused as truncated.
    #[test]
    fn the_longest_statement_of_every_dlq_recorded_producer_is_stored_whole() {
        use crate::recommendation::schema_consts::{CommentPreview, StyleTag, TimeContext};
        let (a, b) = (ValidAddr::strict(A).unwrap(), ValidAddr::strict(B).unwrap());
        let post = PostId::parse(&"p".repeat(59)).unwrap();
        let ev = EventId::parse(&"e".repeat(128)).unwrap();
        let reaction = ReactionType::parse(&"r".repeat(128)).unwrap();
        let preview = CommentPreview::sanitize(&"w".repeat(300));
        let tag = StyleTag::sanitize(&"t".repeat(32)).unwrap();
        let ctx = TimeContext::resolve(&"c".repeat(crate::contract::TIME_CONTEXT_MAX_LEN)).unwrap();
        let slug = GenreSlug::sanitize(&"g".repeat(32)).unwrap();
        let longest = [
            ("follows_edge", nql::follows((&a, false), (&b, false), &ev)),
            ("delete_follows_edge", nql::delete_follows(&a, &b)),
            ("view_event_edge", nql::view_event((&a, false), (&post, false), &ev, u32::MAX)),
            ("creator_affinity_edge", nql::creator_affinity((&a, false), (&b, false), u32::MAX)),
            ("music_listen_edge", nql::music_listen((&a, false), (&post, false), &ev, u32::MAX, 0.1234)),
            ("vid_watch_edge", nql::vid_watch((&a, false), (&post, false), &ev, 7200, 0.1234)),
            ("companion_style_edge", nql::companion_style_preference((&a, false), &tag, 0.1234, &ctx)),
            ("companion_genre_edge", nql::companion_genre_preference((&a, false), i32::MIN, 0.1234)),
            ("genre_preference_edge", nql::declared_genre_preference((&a, false), &slug)),
            ("comments_on_edge", nql::comments_on((&a, false), (&post, false), &ev, &preview, false)),
            ("likes_edge", nql::likes((&a, false), (&post, false), &ev, &reaction, 2.5)),
            ("purchases_edge", nql::purchases((&a, false), (&post, false), &ev)),
            ("bookmarked_edge", nql::bookmarked((&a, false), (&post, false), &ev)),
            ("delete_bookmark_edge", nql::delete_bookmarked(&a, &post)),
        ];
        for (op, q) in longest {
            assert_eq!(Stmt::from_dlq_row(&stored(&q)).map(|_| ()), Ok(()), "{op}: stored form refused ({} chars): {}", q.chars().count(), stored(&q));
            assert_eq!(stored(&q), q.as_str(), "{op}: stored text is cut ({} chars)", q.chars().count());
            // headroom: a new column or property must not push a producer back to the edge
            assert!(q.chars().count() * 2 <= crate::recommendation::graph_dlq::DLQ_STORED_CHARS,
                "{op}: {} chars leaves under 2x headroom below the stored limit", q.chars().count());
        }
    }
}
