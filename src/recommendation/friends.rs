//! What the people you follow did, as one number per work.
//!
//! One read brings the raw actions (who, which work, what, when); every weight and every fade
//! lives in `SIGNALS` below. `GraphClient::refresh_friend_scores` runs the read and stores the
//! result, the feeds only read the stored copy. `sync` first makes the graph follow whom they follow.

use std::collections::HashMap;

use crate::recommendation::graph_client::GraphTraversal;
use crate::recommendation::schema_consts::{
    EDGE_BOOKMARKED, EDGE_COMMENTS_ON, EDGE_LIKES, EDGE_MUSIC_LISTEN, EDGE_PURCHASES, EDGE_SHARED, EDGE_VID_WATCH,
    EDGE_VIEW_EVENT, PROP_BOOKMARKED_AT, PROP_COMMENTED_AT, PROP_EVENT_TIME, PROP_LIKED_AT, PROP_LISTENED_AT,
    PROP_PURCHASED_AT, PROP_SHARED_AT, PROP_WATCHED_AT,
};

/// The people counted: the ones the viewer follows most strongly.
pub(crate) const FRIENDS_READ: usize = 200;
/// The newest actions read from those people. Bounds the answer for someone who follows thousands.
pub(crate) const ACTIONS_READ: usize = 2000;
/// Works kept per person, strongest first.
const WORKS_KEPT: usize = 200;
/// A view this short (seconds) is a scroll past and is not read at all.
pub(crate) const VIEW_MIN_SECS: u32 = 5;
/// A view this long (seconds) counts in full; a shorter one counts in proportion.
const VIEW_FULL_SECS: f32 = 60.0;

/// One kind of action a friend can take on a work.
pub(crate) struct Signal {
    pub edge: &'static str,
    /// The edge property that says when it happened (Unix seconds).
    pub at: &'static str,
    /// The most this kind of action can add to a work's score, however many friends did it.
    weight: f32,
    /// Days until an action counts 1/e (about 37%) of a fresh one.
    fades_days: f32,
}

/// Buying is the strongest sign and lasts the longest; a view is the weakest and fades first.
pub(crate) const SIGNALS: [Signal; 8] = [
    Signal { edge: EDGE_PURCHASES, at: PROP_PURCHASED_AT, weight: 0.15, fades_days: 30.0 },
    Signal { edge: EDGE_SHARED, at: PROP_SHARED_AT, weight: 0.12, fades_days: 15.0 },
    Signal { edge: EDGE_LIKES, at: PROP_LIKED_AT, weight: 0.10, fades_days: 7.0 },
    Signal { edge: EDGE_BOOKMARKED, at: PROP_BOOKMARKED_AT, weight: 0.08, fades_days: 10.0 },
    Signal { edge: EDGE_VID_WATCH, at: PROP_WATCHED_AT, weight: 0.08, fades_days: 14.0 },
    Signal { edge: EDGE_MUSIC_LISTEN, at: PROP_LISTENED_AT, weight: 0.08, fades_days: 10.0 },
    Signal { edge: EDGE_COMMENTS_ON, at: PROP_COMMENTED_AT, weight: 0.05, fades_days: 14.0 },
    Signal { edge: EDGE_VIEW_EVENT, at: PROP_EVENT_TIME, weight: 0.05, fades_days: 3.0 },
];

/// How strong a sum is, in 0..1, on a curve that never goes flat: one friend doing it now gives 0.5,
/// and more friends or fresher actions always give more.
fn strength(sum: f32) -> f32 {
    sum / (sum + 1.0)
}

/// Turn the graph's answer (`friend | work | kind | at | secs`) into what friends add to each work's
/// score, strongest first, keyed by the id the feed uses (the graph says `post:<id>`).
///
/// Per kind of action a friend counts once for a work, by their strongest action, so one person
/// commenting twenty times is still one person. Rows of another shape are skipped.
pub(crate) fn friend_scores(answer: &str, now_unix: i64) -> Vec<(String, f32)> {
    // (work, kind) → friend → how much that friend counts, 0..1
    let mut counted: HashMap<(&str, usize), HashMap<&str, f32>> = HashMap::new();
    for line in answer.lines() {
        let mut cells = line.trim().trim_matches('|').split('|').map(|c| c.trim().trim_matches('"'));
        let (Some(friend), Some(work), Some(kind), Some(at), Some(secs)) =
            (cells.next(), cells.next(), cells.next(), cells.next(), cells.next())
        else {
            continue;
        };
        let (Some(work), Some(kind)) =
            (work.strip_prefix("post:"), SIGNALS.iter().position(|s| s.edge == kind))
        else {
            continue;
        };
        let signal = &SIGNALS[kind];
        // An action without a date, or dated in the future, counts as fresh.
        let age_days = at.parse::<i64>().map_or(0, |at| (now_unix - at).max(0)) as f32 / 86_400.0;
        let mut counts = (-age_days / signal.fades_days).exp();
        if signal.edge == EDGE_VIEW_EVENT {
            counts *= (secs.parse::<f32>().unwrap_or(0.0) / VIEW_FULL_SECS).clamp(0.0, 1.0);
        }
        let best = counted.entry((work, kind)).or_default().entry(friend).or_insert(0.0);
        *best = best.max(counts);
    }

    let mut by_work: HashMap<&str, f32> = HashMap::new();
    for ((work, kind), friends) in &counted {
        *by_work.entry(work).or_insert(0.0) += SIGNALS[*kind].weight * strength(friends.values().sum());
    }
    let mut scores: Vec<(String, f32)> = by_work.into_iter().map(|(work, s)| (work.to_owned(), s)).collect();
    scores.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scores.truncate(WORKS_KEPT);
    scores
}

/// Bring one person's friends up to date in the graph and in what the feeds read: Postgres says who
/// they follow, the graph is made to match, and the friend scores are read again from it.
///
/// It looks at the state, not at one event, so it can run after any follow, unfollow or block, in
/// any order and any number of times, and the hourly run repairs whatever was missed.
pub(crate) async fn sync(pool: &sqlx::PgPool, graph: &dyn GraphTraversal, user: &str) -> anyhow::Result<Vec<(String, f32)>> {
    // A failed read must stay an error: taken as "follows nobody" it would empty the graph.
    let follows = crate::recommendation::candidate_repository::get_everyone_followed(pool, user).await?;
    graph.sync_friends(user, &follows).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 2_000_000_000;
    const DAY: i64 = 86_400;

    fn row(friend: &str, work: &str, kind: &str, days_ago: i64, secs: &str) -> String {
        format!("| \"user:{friend}\" | \"post:{work}\" | \"{kind}\" | {} | {secs} |\n", NOW - days_ago * DAY)
    }
    fn table(rows: &[String]) -> String {
        format!("+---+\n| friend | work | kind | at | secs |\n+---+\n{}+---+\nGot {} rows\n", rows.concat(), rows.len())
    }
    fn score_of(rows: &[String], work: &str) -> f32 {
        friend_scores(&table(rows), NOW).iter().find(|s| s.0 == work).map_or(0.0, |s| s.1)
    }
    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn one_friend_now_gives_half_of_each_weight_and_kinds_add_up() {
        for s in &SIGNALS {
            assert!(near(score_of(&[row("a", "w", s.edge, 0, "60")], "w"), s.weight / 2.0), "{}", s.edge);
        }
        let all: Vec<String> = SIGNALS.iter().map(|s| row("a", "w", s.edge, 0, "60")).collect();
        assert!(near(score_of(&all, "w"), SIGNALS.iter().map(|s| s.weight).sum::<f32>() / 2.0));
    }

    #[test]
    fn more_friends_count_more_and_older_actions_count_less() {
        let bought = |friends: usize, days: i64| {
            let rows: Vec<String> = (0..friends).map(|f| row(&f.to_string(), "w", "purchases", days, "__NULL__")).collect();
            score_of(&rows, "w")
        };
        assert!(bought(1, 0) > bought(1, 7) && bought(1, 7) > bought(1, 30) && bought(1, 30) > 0.0);
        assert!(bought(1, 0) < bought(2, 0) && bought(50, 0) < bought(200, 0) && bought(200, 0) < 0.15);
    }

    #[test]
    fn one_person_is_one_person_however_often_they_act() {
        let once = score_of(&[row("a", "w", "comments_on", 1, "__NULL__")], "w");
        let often: Vec<String> = (1..20).map(|d| row("a", "w", "comments_on", d, "__NULL__")).collect();
        assert!(near(score_of(&often, "w"), once), "their newest action counts, once");
    }

    #[test]
    fn a_short_view_counts_in_proportion_and_a_missing_date_counts_as_fresh() {
        let half = score_of(&[row("a", "w", "view_event", 0, "30")], "w");
        assert!(near(half, 0.05 * 0.5 / 1.5));
        assert!(near(score_of(&["| \"user:a\" | \"post:w\" | \"shared\" | __NULL__ | __NULL__ |\n".into()], "w"), 0.06));
        assert!(near(score_of(&[row("a", "w", "shared", -5, "__NULL__")], "w"), 0.06), "dated in the future");
    }

    #[test]
    fn strongest_first_capped_and_foreign_rows_skipped() {
        let mut rows = vec![
            row("a", "seen", "view_event", 0, "60"),
            row("a", "bought", "purchases", 0, "__NULL__"),
            row("a", "x", "follows", 0, "__NULL__"),
            "| \"user:a\" | \"user:b\" | \"likes\" | 1 | 1 |\n".to_string(),
            "| short |\n".to_string(),
        ];
        let got = friend_scores(&table(&rows), NOW);
        assert_eq!(got.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["bought", "seen"]);
        rows.extend((0..300).map(|i| row("a", &format!("w{i}"), "likes", 0, "__NULL__")));
        assert_eq!(friend_scores(&table(&rows), NOW).len(), WORKS_KEPT);
        assert!(friend_scores("", NOW).is_empty());
    }

    // Live (runs only with DATABASE_URL): who counts as a friend is what Postgres says right now.
    #[tokio::test]
    async fn everyone_followed_leaves_out_the_unfollowed_and_the_banned() {
        let Ok(db) = std::env::var("DATABASE_URL") else { return };
        let pool = sqlx::PgPool::connect(&db).await.expect("connect");
        let tag = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let who: Vec<String> = (0..4).map(|n| format!("0x{:040x}", tag as u128 * 10 + n)).collect();
        for (n, a) in who.iter().enumerate() {
            sqlx::query("INSERT INTO social_users (id, address, is_blocked, inserted_at, updated_at) VALUES (gen_random_uuid(), $1, $2, now(), now())")
                .bind(a).bind(n == 3).execute(&pool).await.unwrap();
        }
        for (n, active) in [(1, true), (2, false), (3, true)] {
            sqlx::query(
                "INSERT INTO follows (id, follower_id, followee_id, is_active, block_number, block_timestamp, amount_paid, inserted_at, updated_at) \
                 SELECT gen_random_uuid(), a.id, b.id, $3, 0, now(), 0, now(), now() FROM social_users a, social_users b WHERE a.address = $1 AND b.address = $2",
            )
            .bind(&who[0]).bind(&who[n]).bind(active).execute(&pool).await.unwrap();
        }
        let got = crate::recommendation::candidate_repository::get_everyone_followed(&pool, &who[0].to_uppercase().replace("0X", "0x")).await;
        sqlx::query("DELETE FROM follows WHERE follower_id IN (SELECT id FROM social_users WHERE address = ANY($1))").bind(&who).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM social_users WHERE address = ANY($1)").bind(&who).execute(&pool).await.unwrap();
        assert_eq!(got.unwrap(), [who[1].clone()]);
    }
}
