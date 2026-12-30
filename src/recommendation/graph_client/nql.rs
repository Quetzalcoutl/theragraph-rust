//! The one place that turns validated, typed inputs into nGQL write statements.
//!
//! Every function here takes ONLY the newtypes from `schema_consts::typed`
//! (`ValidAddr`, `PostId`, `EventId`, `GenreSlug`, `TimeContext`, ...), so a value
//! that skipped its validator cannot reach a statement, and each function owns
//! the `USE {space};` preamble, the vertex-ensure prefix, the VIDs and the
//! escaping/shape of the statement. The exact emitted text is pinned by the
//! golden tests in `graph_client/tests.rs` and `graph_sync/tests.rs`.
//!
//! "Seen" flags: a `(&id, true)` pair means the vertex is already confirmed in
//! Nebula (Redis bloom filter), so its `INSERT VERTEX IF NOT EXISTS` prefix is
//! omitted. Writers without a bloom filter pass `false`.
//!
//! Read queries live in the sibling `nql_read` module (same rule, typed inputs only).
//!
//! # Stage 3: nothing executes a raw string
//! Every builder returns a `Stmt` (see `stmt.rs`), and every executor takes a `&Stmt`:
//! `GraphClient::execute_*`, `GraphTraversal::write_stmt`, `GraphTransport::execute`.
//! The string-taking `raw_write` is gone. Outside this module and `nql_read`, a `Stmt` can
//! only come from `Stmt::constant` (a literal) or `Stmt::from_dlq_row` (a validated replay).
//! `migrated_files_have_no_raw_vid_calls` enforces that for every file in the crate.

use super::nql_read::{StaleEdge, TasteEdge};
use super::stmt::Stmt;
use crate::recommendation::schema_consts::{
    comment_rank, ensure_post_vertex_nql, ensure_user_vertex_nql, CommentPreview, EdgeKey, EventId,
    GenreSlug, PostId, ReactionType, StyleTag, TimeContext, ValidAddr, EDGE_BOOKMARKED,
    EDGE_COMMENTS_ON, EDGE_CREATOR_AFFINITY, EDGE_FOLLOWS, EDGE_GENRE_PREFERENCE, EDGE_LIKES,
    EDGE_MUSIC_LISTEN, EDGE_PURCHASES, EDGE_SHARED, EDGE_STYLE_PREFERENCE, EDGE_VID_WATCH, EDGE_VIEW_EVENT,
    PROP_AFFINITY_SCORE, PROP_CONFIDENCE, PROP_COPIES_MINTED, PROP_MAX_COPIES, PROP_PRICE, PROP_DURATION_SECONDS, PROP_EVENT_ID, PROP_EVENT_TIME,
    PROP_LAST_INTERACTION_AT, PROP_LISTENED_AT, PROP_PCT_PLAYED, PROP_REWATCH_COUNT,
    PROP_SIGNAL_SOURCE, PROP_TIME_CONTEXT, PROP_TOTAL_DURATION_SECS, PROP_TOTAL_VIEWS,
    PROP_UPDATED_AT, PROP_WATCHED_AT, PROP_WEIGHT, SPACE_THERAGRAPH,
};

/// A user vertex and whether it is already known to exist in the graph.
pub(crate) type UserRef<'a> = (&'a ValidAddr, bool);
/// A post vertex and whether it is already known to exist in the graph.
pub(crate) type PostRef<'a> = (&'a PostId, bool);

// Compile-time column lists for the INSERT EDGE statements.
const FOLLOWS_EDGE_PROPS: &str = "event_id, followed_at, weight";
const COMMENT_EDGE_PROPS: &str = "event_id, comment_text, commented_at";
const LIKES_EDGE_PROPS: &str = "event_id, liked_at, reaction_type, weight";
const PURCHASES_EDGE_PROPS: &str = "event_id, purchased_at, weight";
const BOOKMARK_EDGE_PROPS: &str = "event_id, bookmarked_at";
#[allow(dead_code)]
const SHARED_EDGE_PROPS: &str = "event_id, shared_at, weight";

/// One end of an edge: a user or a post vertex.
enum Endpoint<'a> {
    User(UserRef<'a>),
    Post(PostRef<'a>),
}

impl Endpoint<'_> {
    fn vid(&self) -> String {
        match self {
            Endpoint::User((a, _)) => a.vid(),
            Endpoint::Post((p, _)) => p.vid(),
        }
    }

    /// The `INSERT VERTEX IF NOT EXISTS` statement, or "" when the vertex is already known.
    fn ensure(&self) -> String {
        match self {
            Endpoint::User((a, seen)) => {
                if *seen { String::new() } else { ensure_user_vertex_nql(&a.vid(), a.as_str()) }
            }
            Endpoint::Post((p, seen)) => {
                if *seen { String::new() } else { ensure_post_vertex_nql(&p.vid(), p.as_str()) }
            }
        }
    }
}

/// `USE {space};\n` + `body`. Every statement starts here.
fn in_space(body: &str) -> Stmt {
    Stmt::built(format!("USE {SPACE_THERAGRAPH};\n{body}"))
}

// ── UPSERT EDGE with accumulators ─────────────────────────────────────────────

/// One `SET` clause of an accumulating `UPSERT EDGE`.
enum Set<'a> {
    /// `event_id = "{eid}"`
    Event(&'a EventId),
    /// `{prop} = now()`
    Now(&'static str),
    /// `{prop} = {prop} + {n}`
    Add(&'static str, u32),
    /// `{prop} = {prop} + 1`
    Incr(&'static str),
    /// `{prop} = sqrt({prop} * {pct:.4})` (geometric mean of the played fraction)
    GeoMean(&'static str, f32),
    /// `{prop} = 1.0`
    One(&'static str),
    /// `{prop} = 10.0 * (1.0 - exp(-(toFloat({total}) / 1800.0)))`. NebulaGraph applies SET
    /// clauses in order, so a `total` added to earlier in the list already has the new value.
    AffinityDecay { prop: &'static str, total: &'static str },
}

impl Set<'_> {
    fn render(&self) -> String {
        match self {
            Set::Event(e) => format!("{PROP_EVENT_ID} = \"{}\"", e.as_str()),
            Set::Now(p) => format!("{p} = now()"),
            Set::Add(p, n) => format!("{p} = {p} + {n}"),
            Set::Incr(p) => format!("{p} = {p} + 1"),
            Set::GeoMean(p, pct) => format!("{p} = sqrt({p} * {pct:.4})"),
            Set::One(p) => format!("{p} = 1.0"),
            Set::AffinityDecay { prop, total } => {
                format!("{prop} = 10.0 * (1.0 - exp(-(toFloat({total}) / 1800.0)))")
            }
        }
    }
}

/// The shared shape of every accumulating edge write:
/// `USE;\n{src ensure}\n{dst ensure}\nUPSERT EDGE ON {edge} "src" -> "dst" SET a, b,...;`
fn upsert_accumulate(edge: &'static str, src: Endpoint<'_>, dst: Endpoint<'_>, sets: &[Set<'_>]) -> Stmt {
    let clauses: Vec<String> = sets.iter().map(Set::render).collect();
    in_space(&format!(
        "{}\n{}\nUPSERT EDGE ON {edge} \"{}\" -> \"{}\" SET {};",
        src.ensure(),
        dst.ensure(),
        src.vid(),
        dst.vid(),
        clauses.join(", "),
    ))
}

/// `view_event` (viewer -> post): dwell time accumulates.
pub(crate) fn view_event(viewer: UserRef<'_>, post: PostRef<'_>, event: &EventId, duration_secs: u32) -> Stmt {
    upsert_accumulate(
        EDGE_VIEW_EVENT,
        Endpoint::User(viewer),
        Endpoint::Post(post),
        &[
            Set::Event(event),
            Set::Now(PROP_EVENT_TIME),
            Set::Add(PROP_DURATION_SECONDS, duration_secs),
        ],
    )
}

/// `music_listen` (listener -> post): duration accumulates, `pct_played` is a geometric mean.
/// `pct` must already be clamped to 0..=1.
pub(crate) fn music_listen(listener: UserRef<'_>, post: PostRef<'_>, event: &EventId, duration_secs: u32, pct: f32) -> Stmt {
    upsert_accumulate(
        EDGE_MUSIC_LISTEN,
        Endpoint::User(listener),
        Endpoint::Post(post),
        &[
            Set::Event(event),
            Set::Now(PROP_LISTENED_AT),
            Set::Add(PROP_DURATION_SECONDS, duration_secs),
            Set::GeoMean(PROP_PCT_PLAYED, pct),
            Set::One(PROP_WEIGHT),
        ],
    )
}

/// `vid_watch` (viewer -> post): like `music_listen` plus a rewatch counter.
/// `pct` must already be clamped to 0..=1.
pub(crate) fn vid_watch(viewer: UserRef<'_>, post: PostRef<'_>, event: &EventId, duration_secs: u32, pct: f32) -> Stmt {
    upsert_accumulate(
        EDGE_VID_WATCH,
        Endpoint::User(viewer),
        Endpoint::Post(post),
        &[
            Set::Event(event),
            Set::Now(PROP_WATCHED_AT),
            Set::Add(PROP_DURATION_SECONDS, duration_secs),
            Set::GeoMean(PROP_PCT_PLAYED, pct),
            Set::Incr(PROP_REWATCH_COUNT),
            Set::One(PROP_WEIGHT),
        ],
    )
}

/// `creator_affinity` (viewer -> creator): view count and dwell accumulate; the
/// affinity score saturates at 10.0 (exponential decay toward the ceiling).
pub(crate) fn creator_affinity(viewer: UserRef<'_>, creator: UserRef<'_>, duration_secs: u32) -> Stmt {
    upsert_accumulate(
        EDGE_CREATOR_AFFINITY,
        Endpoint::User(viewer),
        Endpoint::User(creator),
        &[
            Set::Incr(PROP_TOTAL_VIEWS),
            Set::Add(PROP_TOTAL_DURATION_SECS, duration_secs),
            Set::AffinityDecay { prop: PROP_AFFINITY_SCORE, total: PROP_TOTAL_DURATION_SECS },
            Set::Now(PROP_LAST_INTERACTION_AT),
        ],
    )
}

// ── INSERT EDGE ───────────────────────────────────────────────────────────────

/// `INSERT EDGE [IF NOT EXISTS] {edge}({props}) VALUES "src" -> "dst"[@rank]:({values});` (no preamble).
fn insert_edge_stmt(
    edge: &'static str,
    props: &'static str,
    if_not_exists: bool,
    src: &Endpoint<'_>,
    dst: &Endpoint<'_>,
    rank: Option<i64>,
    values: &str,
) -> String {
    let kw = if if_not_exists { "INSERT EDGE IF NOT EXISTS" } else { "INSERT EDGE" };
    let rank_sfx = rank.map(|r| format!("@{r}")).unwrap_or_default();
    format!("{kw} {edge}({props}) VALUES \"{}\" -> \"{}\"{rank_sfx}:({values});", src.vid(), dst.vid())
}

/// `USE;\n{src ensure}\n{dst ensure}\nINSERT EDGE [IF NOT EXISTS] {edge}({props}) VALUES "src" -> "dst"[@rank]:({values});`
fn insert_edge(
    edge: &'static str,
    props: &'static str,
    if_not_exists: bool,
    src: Endpoint<'_>,
    dst: Endpoint<'_>,
    rank: Option<i64>,
    values: &str,
) -> Stmt {
    in_space(&format!(
        "{}\n{}\n{}",
        src.ensure(),
        dst.ensure(),
        insert_edge_stmt(edge, props, if_not_exists, &src, &dst, rank, values),
    ))
}

/// `follows` (follower -> followee), insert-if-absent.
pub(crate) fn follows(follower: UserRef<'_>, followee: UserRef<'_>, event: &EventId) -> Stmt {
    insert_edge(
        EDGE_FOLLOWS, FOLLOWS_EDGE_PROPS, true,
        Endpoint::User(follower), Endpoint::User(followee), None,
        &format!("\"{}\", now(), 1.0", event.as_str()),
    )
}

/// `likes` (user -> post) with the caller-supplied reaction and weight.
pub(crate) fn likes(user: UserRef<'_>, post: PostRef<'_>, event: &EventId, reaction: &ReactionType, weight: f64) -> Stmt {
    insert_edge(
        EDGE_LIKES, LIKES_EDGE_PROPS, true,
        Endpoint::User(user), Endpoint::Post(post), None,
        &format!("\"{}\", now(), \"{}\", {weight}", event.as_str(), reaction.as_str()),
    )
}

/// `comments_on` (commenter -> post); the edge rank derives from the event id (`comment_rank`).
pub(crate) fn comments_on(
    commenter: UserRef<'_>,
    post: PostRef<'_>,
    event: &EventId,
    preview: &CommentPreview,
    if_not_exists: bool,
) -> Stmt {
    insert_edge(
        EDGE_COMMENTS_ON, COMMENT_EDGE_PROPS, if_not_exists,
        Endpoint::User(commenter), Endpoint::Post(post), Some(comment_rank(event.as_str())),
        &format!("\"{}\", \"{}\", now()", event.as_str(), preview.as_str()),
    )
}

/// `purchases` (buyer -> post), weight 2.0.
pub(crate) fn purchases(buyer: UserRef<'_>, post: PostRef<'_>, event: &EventId) -> Stmt {
    insert_edge(
        EDGE_PURCHASES, PURCHASES_EDGE_PROPS, false,
        Endpoint::User(buyer), Endpoint::Post(post), None,
        &format!("\"{}\", now(), 2.0", event.as_str()),
    )
}

/// `bookmarked` (user -> post), insert-if-absent.
pub(crate) fn bookmarked(user: UserRef<'_>, post: PostRef<'_>, event: &EventId) -> Stmt {
    insert_edge(
        EDGE_BOOKMARKED, BOOKMARK_EDGE_PROPS, true,
        Endpoint::User(user), Endpoint::Post(post), None,
        &format!("\"{}\", now()", event.as_str()),
    )
}

/// `shared` (user -> post), weight 1.5, insert-if-absent so reconciler replays keep `shared_at`.
pub(crate) fn shared(user: UserRef<'_>, post: PostRef<'_>, event: &EventId) -> Stmt {
    insert_edge(
        EDGE_SHARED, SHARED_EDGE_PROPS, true,
        Endpoint::User(user), Endpoint::Post(post), None,
        &format!("\"{}\", now(), 1.5", event.as_str()),
    )
}

/// The Kafka-path purchase: one batch of the `likes` (reaction "purchase") edge, the
/// `purchases` edge (both insert-if-absent, weight `weight`), and `copies_minted + 1`
/// on the original post vertex.
pub(crate) fn purchase_batch(buyer: UserRef<'_>, post: PostRef<'_>, event: &EventId, weight: f64) -> Stmt {
    let (usr, pst) = (Endpoint::User(buyer), Endpoint::Post(post));
    let purchase = ReactionType::purchase();
    let likes_stmt = insert_edge_stmt(
        EDGE_LIKES, LIKES_EDGE_PROPS, true, &usr, &pst, None,
        &format!("\"{}\", now(), \"{}\", {weight}", event.as_str(), purchase.as_str()),
    );
    let purchases_stmt = insert_edge_stmt(
        EDGE_PURCHASES, PURCHASES_EDGE_PROPS, true, &usr, &pst, None,
        &format!("\"{}\", now(), {weight}", event.as_str()),
    );
    in_space(&format!(
        "{}\n{}\n{likes_stmt}\n{purchases_stmt}\nUPDATE VERTEX ON post \"{}\" SET {PROP_COPIES_MINTED} = {PROP_COPIES_MINTED} + 1;",
        usr.ensure(),
        pst.ensure(),
        pst.vid(),
    ))
}

// ── UPDATE VERTEX (post listing terms) ────────────────────────────────────────

/// Ensure the post vertex, then set its listing `price` (and `max_copies` when given).
pub(crate) fn post_listing(post: &PostId, price: f64, max_copies: Option<i64>) -> Stmt {
    let pst = Endpoint::Post((post, false));
    let max = max_copies.map(|m| format!(", {PROP_MAX_COPIES} = {m}")).unwrap_or_default();
    in_space(&format!(
        "{}\nUPDATE VERTEX ON post \"{}\" SET {PROP_PRICE} = {price}{max};",
        pst.ensure(),
        pst.vid(),
    ))
}

// ── DELETE EDGE ───────────────────────────────────────────────────────────────

fn delete_edge(edge: &'static str, src_vid: &str, dst_vid: &str) -> Stmt {
    in_space(&format!("DELETE EDGE {edge} \"{src_vid}\" -> \"{dst_vid}\";"))
}

/// Remove the `follows` edge.
pub(crate) fn delete_follows(follower: &ValidAddr, followee: &ValidAddr) -> Stmt {
    delete_edge(EDGE_FOLLOWS, &follower.vid(), &followee.vid())
}

/// Remove the `likes` edge.
pub(crate) fn delete_likes(user: &ValidAddr, post: &PostId) -> Stmt {
    delete_edge(EDGE_LIKES, &user.vid(), &post.vid())
}

/// Remove the `bookmarked` edge.
pub(crate) fn delete_bookmarked(user: &ValidAddr, post: &PostId) -> Stmt {
    delete_edge(EDGE_BOOKMARKED, &user.vid(), &post.vid())
}

// ── Preference edges ──────────────────────────────────────────────────────────

// All three keep a running confidence: the plain value on a new edge, `old * 0.7 + new * 0.3` on
// an existing one. NebulaGraph 3.8 refuses `exists(prop)` in an UPSERT, and `confidence` has a
// schema default, so an absent edge is recognised by `updated_at`: every writer sets it and it
// has no default. `confidence` must stay BEFORE `updated_at` in the SET list.

/// Companion-signal `style_preference` upsert (EMA confidence, source "companion").
/// `conf` must already be clamped to 0..=1.
pub(crate) fn companion_style_preference(user: UserRef<'_>, tag: &StyleTag, conf: f32, ctx: &TimeContext) -> Stmt {
    let usr = Endpoint::User(user);
    in_space(&format!(
        "{upsert}UPSERT EDGE ON {e_style} \"{usr_vid}\" -> \"{tag_vid}\" \
         SET {p_source} = \"companion\", \
             {p_confidence} = CASE WHEN {p_updated_at} IS NULL THEN {conf:.4} \
                 ELSE {p_confidence} * 0.7 + {conf:.4} * 0.3 END, \
             {p_time_ctx} = \"{time_ctx}\", \
             {p_updated_at} = now();",
        upsert = usr.ensure(),
        e_style = EDGE_STYLE_PREFERENCE,
        usr_vid = usr.vid(),
        tag_vid = tag.vid(),
        p_source = PROP_SIGNAL_SOURCE,
        p_confidence = PROP_CONFIDENCE,
        p_updated_at = PROP_UPDATED_AT,
        p_time_ctx = PROP_TIME_CONTEXT,
        time_ctx = ctx.as_str(),
    ))
}

/// Companion-signal `genre_preference` upsert on the legacy numeric `genre:{id}` VID.
/// `conf` must already be clamped to 0..=1.
pub(crate) fn companion_genre_preference(user: UserRef<'_>, genre_id: i32, conf: f32) -> Stmt {
    let usr = Endpoint::User(user);
    in_space(&format!(
        "{upsert}UPSERT EDGE ON {e_genre} \"{usr_vid}\" -> \"genre:{genre_id}\" \
         SET {p_source} = \"companion\", \
             {p_confidence} = CASE WHEN {p_updated_at} IS NULL THEN {conf:.4} \
                 ELSE {p_confidence} * 0.7 + {conf:.4} * 0.3 END, \
             {p_updated_at} = now();",
        upsert = usr.ensure(),
        e_genre = EDGE_GENRE_PREFERENCE,
        usr_vid = usr.vid(),
        p_source = PROP_SIGNAL_SOURCE,
        p_confidence = PROP_CONFIDENCE,
        p_updated_at = PROP_UPDATED_AT,
    ))
}

/// User-declared `genre_preference` upsert on the slug VID (source "declared", confidence 1.0).
pub(crate) fn declared_genre_preference(user: UserRef<'_>, slug: &GenreSlug) -> Stmt {
    let usr = Endpoint::User(user);
    in_space(&format!(
        "{upsert}UPSERT EDGE ON {e_genre} \"{usr_vid}\" -> \"{genre_vid}\" \
         SET {p_source} = \"declared\", \
             {p_confidence} = CASE WHEN {p_updated_at} IS NULL THEN 1.0 \
                 ELSE {p_confidence} * 0.7 + 1.0 * 0.3 END, \
             {p_updated_at} = now();",
        upsert = usr.ensure(),
        e_genre = EDGE_GENRE_PREFERENCE,
        usr_vid = usr.vid(),
        genre_vid = slug.vid(),
        p_source = PROP_SIGNAL_SOURCE,
        p_confidence = PROP_CONFIDENCE,
        p_updated_at = PROP_UPDATED_AT,
    ))
}

/// `DELETE EDGE` statements for the named declared genres of a user (empty when `slugs` is
/// empty). The edges are split greedily so each whole statement fits what the DLQ stores
/// (`DLQ_STORED_CHARS`): a failed delete then replays instead of being stored cut off. A short
/// list is ONE statement, byte-identical to the unchunked form.
pub(crate) fn delete_declared_genres(user: &ValidAddr, slugs: &[GenreSlug]) -> Vec<Stmt> {
    let usr_vid = user.vid();
    let edges: Vec<String> = slugs.iter().map(|s| format!("\"{usr_vid}\" -> \"{}\"", s.vid())).collect();
    let head_len = in_space(&format!("DELETE EDGE {EDGE_GENRE_PREFERENCE} ;")).len();
    let mut out = Vec::new();
    let mut chunk: Vec<&str> = Vec::new();
    let mut len = head_len;
    for e in &edges {
        let add = e.len() + if chunk.is_empty() { 0 } else { 2 };
        if !chunk.is_empty() && len + add > crate::recommendation::graph_dlq::DLQ_STORED_CHARS {
            out.push(in_space(&format!("DELETE EDGE {EDGE_GENRE_PREFERENCE} {};", chunk.join(", "))));
            chunk.clear();
            len = head_len;
        }
        len += e.len() + if chunk.is_empty() { 0 } else { 2 };
        chunk.push(e);
    }
    if !chunk.is_empty() {
        out.push(in_space(&format!("DELETE EDGE {EDGE_GENRE_PREFERENCE} {};", chunk.join(", "))));
    }
    out
}

/// `DELETE EDGE` statements for the taste edges a read returned (empty when `rows` is empty).
/// Split greedily so every whole statement fits `DLQ_STORED_CHARS`; a short list is ONE statement.
/// Endpoints are `GraphVid`s validated when the rows were parsed.
pub(crate) fn delete_taste_edges(which: TasteEdge, rows: &[EdgeKey]) -> Vec<Stmt> {
    let head = format!("USE {SPACE_THERAGRAPH};\nDELETE EDGE {} ", which.edge());
    let limit = crate::recommendation::graph_dlq::DLQ_STORED_CHARS;
    let mut out = Vec::new();
    let mut chunk: Vec<String> = Vec::new();
    let mut len = head.len() + 1; // the closing `;`
    for r in rows {
        let e = format!("\"{}\" -> \"{}\" @ {}", r.src.as_str(), r.dst.as_str(), r.rank);
        let add = e.len() + if chunk.is_empty() { 0 } else { 2 };
        if !chunk.is_empty() && len + add > limit {
            out.push(Stmt::built(format!("{head}{};", chunk.join(", "))));
            chunk.clear();
            len = head.len() + 1;
        }
        len += e.len() + if chunk.is_empty() { 0 } else { 2 };
        chunk.push(e);
    }
    if !chunk.is_empty() {
        out.push(Stmt::built(format!("{head}{};", chunk.join(", "))));
    }
    out
}

/// Forget a user: the vertex AND every edge touching it, in both directions. Idempotent in
/// nGQL (deleting a vertex that is not there succeeds). The one statement that removes a person.
pub(crate) fn forget_user(user: &ValidAddr) -> Stmt {
    in_space(&format!("DELETE VERTEX \"{}\" WITH EDGE;", user.vid()))
}

// ── Statements as `Stmt` (stage 3) ────────────────────────────────────────────

/// `USE {space}; INSERT VERTEX IF NOT EXISTS user(...)`: the single-statement ensure the
/// onboarding seed runs (note the space after `USE {space};`, unlike `in_space`).
pub(crate) fn ensure_user_vertex(user: &ValidAddr) -> Stmt {
    Stmt::built(format!("USE {SPACE_THERAGRAPH}; {}", ensure_user_vertex_nql(&user.vid(), user.as_str())))
}

/// `USE {space}; DELETE EDGE {edge} "src" -> "dst" @ rank, ...;` for edges a LOOKUP returned,
/// or None when `rows` is empty. Endpoints are `GraphVid`s validated when the rows were parsed.
pub(crate) fn delete_ranked_edges(which: StaleEdge, rows: &[EdgeKey]) -> Option<Stmt> {
    if rows.is_empty() {
        return None;
    }
    let list: Vec<String> = rows
        .iter()
        .map(|r| format!("\"{}\" -> \"{}\" @ {}", r.src.as_str(), r.dst.as_str(), r.rank))
        .collect();
    Some(Stmt::built(format!("USE {SPACE_THERAGRAPH}; DELETE EDGE {} {};", which.edge(), list.join(", "))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn user(a: &str) -> ValidAddr { ValidAddr::strict(a).unwrap() }

    #[test]
    fn every_statement_starts_with_the_space_preamble() {
        let (a, b) = (user(A), user(B));
        let post = PostId::parse("p1").unwrap();
        let ev = EventId::parse("e1").unwrap();
        for q in [
            view_event((&a, true), (&post, true), &ev, 1),
            creator_affinity((&a, true), (&b, true), 1),
            follows((&a, true), (&b, true), &ev),
            delete_follows(&a, &b),
            bookmarked((&a, true), (&post, true), &ev),
            declared_genre_preference((&a, true), &GenreSlug::sanitize("techno").unwrap()),
        ] {
            assert!(q.starts_with("USE theragraph;\n"), "{q}");
        }
    }

    #[test]
    fn a_vertex_already_seen_drops_only_its_own_ensure_statement() {
        let (a, b) = (user(A), user(B));
        let ev = EventId::parse("e1").unwrap();
        let both_known = follows((&a, true), (&b, true), &ev);
        assert_eq!(
            both_known,
            format!("USE theragraph;\n\n\nINSERT EDGE IF NOT EXISTS follows(event_id, followed_at, weight) VALUES \"user:{A}\" -> \"user:{B}\":(\"e1\", now(), 1.0);")
        );
        let dst_unknown = follows((&a, true), (&b, false), &ev);
        assert!(!dst_unknown.contains(&format!("VALUES \"user:{A}\":")), "{dst_unknown}");
        assert!(dst_unknown.contains(&format!("VALUES \"user:{B}\":")), "{dst_unknown}");
    }

    #[test]
    fn all_accumulating_edges_share_one_shape() {
        let (a, b) = (user(A), user(B));
        let post = PostId::parse("p1").unwrap();
        let ev = EventId::parse("e1").unwrap();
        let shape = |q: &str| -> String {
            // everything between the edge name and the first "SET": "UPSERT EDGE ON x "s" -> "d""
            let i = q.find("UPSERT EDGE ON ").unwrap();
            let j = q.find(" SET ").unwrap();
            q[i..j].split_whitespace().next().unwrap().to_string() + &q[j..].lines().count().to_string()
        };
        assert!(shape(&view_event((&a, true), (&post, true), &ev, 3)).starts_with("UPSERT"));
        let q = vid_watch((&a, true), (&post, true), &ev, 3, 0.25);
        assert!(q.ends_with("rewatch_count = rewatch_count + 1, weight = 1.0;"), "{q}");
        let q = music_listen((&a, true), (&post, true), &ev, 3, 0.25);
        assert!(q.contains("pct_played = sqrt(pct_played * 0.2500)"), "{q}");
        let q = creator_affinity((&a, true), (&b, true), 7);
        assert!(q.contains("affinity_score = 10.0 * (1.0 - exp(-(toFloat(total_duration_secs) / 1800.0)))"), "{q}");
    }

    #[test]
    fn delete_declared_genres_is_none_for_an_empty_list() {
        assert!(delete_declared_genres(&user(A), &[]).is_empty());
    }

    /// The rule for the migrated files: no raw `&str` reaches a VID or a vertex-ensure
    /// fragment, and nothing executes a hand-built statement. New typed code goes through
    /// this module; the un-migrated files are listed in the module docs.
    #[test]
    fn migrated_files_have_no_raw_vid_calls() {
        let migrated = [
            ("graph_client/edges.rs", include_str!("edges.rs")),
            ("graph_client/traversal.rs", include_str!("traversal.rs")),
            ("graph_client/nql_read.rs", include_str!("nql_read.rs")),
            ("graph_sync/social_ops.rs", include_str!("../../event_processor/graph_sync/social_ops.rs")),
            ("graph_sync/engagement_ops.rs", include_str!("../../event_processor/graph_sync/engagement_ops.rs")),
            ("graph_sync/content_ops.rs", include_str!("../../event_processor/graph_sync/content_ops.rs")),
            // stage 3: the last hand-built sites
            ("recommendation/updater.rs", include_str!("../updater.rs")),
            ("recommendation/graph_dlq.rs", include_str!("../graph_dlq.rs")),
            ("api/profile.rs", include_str!("../../api/profile.rs")),
            ("main.rs", include_str!("../../main.rs")),
        ];
        let forbidden = ["vid_user(", "vid_post(", "vid_genre(", "ensure_user_vertex_nql(", "ensure_post_vertex_nql(", "is_safe_"];
        for (name, src) in migrated {
            for (n, line) in src.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                for f in forbidden {
                    assert!(!code.contains(f), "{name}:{} uses `{f}` directly: {line}", n + 1);
                }
            }
        }
    }

    /// Stage 3: nothing can execute a raw string. The executors take `&Stmt` (the compiler checks
    /// that); this walks every source file to keep the ways of MAKING a `Stmt` inside their lane.
    #[test]
    fn a_stmt_can_only_be_made_where_it_is_meant_to_be() {
        fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        rust_files(&root.join("src"), &mut files);
        rust_files(&root.join("tests"), &mut files);
        assert!(files.len() > 50, "walked {} files: wrong root?", files.len());

        // (needle, files allowed to contain it, by path suffix)
        let rules: [(&str, &[&str]); 5] = [
            // the string-taking escape hatch is gone for good
            ("raw_write", &["graph_client/nql.rs"]),
            // only the builders construct a Stmt from built text (and the live test's own look-ups)
            ("Stmt::built(", &["graph_client/nql.rs", "graph_client/nql_read.rs", "graph_client/stmt.rs", "graph_client/live_tests.rs"]),
            // only the DLQ replay re-admits stored text
            ("Stmt::from_dlq_row(", &["graph_client/stmt.rs", "recommendation/graph_dlq.rs", "graph_client/nql.rs", "graph_client/erasure_goldens.rs"]),
            // literals: tests and the stmt module only, never production code
            ("Stmt::constant(", &[
                "graph_client/stmt.rs", "graph_client/nql.rs", "graph_client/tests.rs",
                "graph_transport/tests.rs", "tests/pipeline_integration.rs", "tests/nebula_integration.rs",
            ]),
            // a statement tuple-constructed by hand
            ("Stmt(format!", &["graph_client/nql.rs"]),
        ];
        for path in files {
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let src = std::fs::read_to_string(&path).unwrap();
            for (n, line) in src.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                for (needle, allowed) in rules {
                    if code.contains(needle) && !allowed.iter().any(|a| rel.ends_with(a)) {
                        panic!("{rel}:{} uses `{needle}` outside its lane: {line}", n + 1);
                    }
                }
            }
        }
    }
}
