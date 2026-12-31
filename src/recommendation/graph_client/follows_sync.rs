//! Making the graph follow whom a person follows in Postgres.

use anyhow::Result;
use std::collections::HashSet;

use super::traversal::checked_address;
use super::{nql, nql_read, GraphClient, GraphTransport};
use crate::recommendation::follow_suggestions::parse_vid_column;
use crate::recommendation::schema_consts::ValidAddr;

/// Follows read back from the graph for one person. Someone who follows more has the rest inserted
/// again (harmless), and an unfollow among the unread ones waits until fewer remain.
const FOLLOWS_READ: usize = 50_000;

impl<T: GraphTransport> GraphClient<T> {
    /// Add the `follows` edges this person lacks, delete the ones they should not have, then read
    /// their friend scores again. Only differences are written, so a repeat costs one read.
    ///
    /// The scores are refreshed even when a write failed (they still get newer), but the error is
    /// returned, because the caller must try again.
    pub async fn sync_friends(&self, user_address: &str, follows: &[String]) -> Result<Vec<(String, f32)>> {
        let user = checked_address(user_address, "sync_friends")?;
        let written = self.match_follows(&user, follows).await;
        let scores = self.refresh_friend_scores(user.as_str()).await?;
        written.map(|()| scores)
    }

    async fn match_follows(&self, user: &ValidAddr, follows: &[String]) -> Result<()> {
        let answer = self.execute_query(&nql_read::follows_of(user, FOLLOWS_READ)).await?;
        let have: HashSet<String> = parse_vid_column(&answer);
        let want: HashSet<String> = follows.iter().filter_map(|a| ValidAddr::normalizing(a)).map(|a| a.vid()).collect();

        for delete in nql::unfollow_all(user, &people(have.difference(&want))) {
            self.execute_write(&delete).await?;
        }
        for new in people(want.difference(&have)).chunks(nql::FOLLOWS_PER_STATEMENT) {
            self.execute_write(&nql::follow_all(user, new)).await?;
        }
        Ok(())
    }
}

/// The people behind `user:<address>` vertices, in a fixed order; anything else is skipped.
fn people<'a>(vids: impl Iterator<Item = &'a String>) -> Vec<ValidAddr> {
    let mut found: Vec<ValidAddr> =
        vids.filter_map(|v| v.strip_prefix("user:")).filter_map(ValidAddr::strict).collect();
    found.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    found
}

#[cfg(test)]
mod tests {
    use super::super::Stmt;
    use super::*;
    use crate::recommendation::graph_transport::LINE_MAX_CHARS;
    use std::sync::{Arc, Mutex};

    const ME: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fn person(n: usize) -> String {
        format!("0x{n:040x}")
    }

    /// Answers the follows read with `have`, records every statement, and can refuse writes.
    #[derive(Clone)]
    struct Graph {
        have: Vec<String>,
        writes_fail: bool,
        sent: Arc<Mutex<Vec<String>>>,
    }
    impl GraphTransport for Graph {
        fn execute(&self, q: &Stmt) -> impl std::future::Future<Output = Result<String>> + Send {
            let q = q.to_string();
            self.sent.lock().unwrap().push(q.clone());
            let answer = if q.contains("AS fid") {
                Ok(self.have.iter().map(|a| format!("| \"user:{a}\" |\n")).collect())
            } else if self.writes_fail && (q.contains("INSERT") || q.contains("DELETE")) {
                Err(anyhow::anyhow!("refused"))
            } else {
                Ok(String::new())
            };
            async move { answer }
        }
    }

    async fn sync(have: &[String], want: &[String], writes_fail: bool) -> (Result<Vec<(String, f32)>>, Vec<String>) {
        let graph = Graph { have: have.to_vec(), writes_fail, sent: Arc::default() };
        let out = GraphClient::with_transport(graph.clone()).sync_friends(ME, want).await;
        let sent = graph.sent.lock().unwrap().clone();
        (out, sent)
    }

    #[tokio::test]
    async fn only_the_differences_are_written_and_the_scores_are_read_last() {
        let (kept, left, new) = (person(1), person(2), person(3));
        let (out, sent) = sync(&[kept.clone(), left.clone()], &[kept.clone(), new.to_uppercase().replace("0X", "0x")], false).await;
        out.unwrap();
        assert_eq!(sent.len(), 4, "{sent:#?}");
        assert_eq!(sent[1], format!("USE theragraph;\nDELETE EDGE follows \"user:{ME}\" -> \"user:{left}\";"));
        assert!(sent[2].ends_with(&format!(
            "\nINSERT EDGE IF NOT EXISTS follows(event_id, followed_at, weight) VALUES \"user:{ME}\" -> \"user:{new}\":(\"sync\", now(), 1.0);"
        )), "{}", sent[2]);
        assert!(!sent[1].contains(&kept) && !sent[2].contains(&kept));
        assert!(sent[3].contains("AS friend"), "scores read after the follows changed");
    }

    #[tokio::test]
    async fn nothing_changed_writes_nothing() {
        let all: Vec<String> = (1..5).map(person).collect();
        let (out, sent) = sync(&all, &all, false).await;
        out.unwrap();
        assert_eq!(sent.len(), 2);
    }

    #[tokio::test]
    async fn a_long_list_is_split_and_every_statement_reaches_the_console_whole() {
        let all: Vec<String> = (1..=95).map(person).collect();
        for (have, want) in [(&[][..], &all[..]), (&all[..], &[][..])] {
            let (out, sent) = sync(have, want, false).await;
            out.unwrap();
            assert!(sent.len() > 3, "{}", sent.len());
            assert!(sent.iter().flat_map(|q| q.lines()).all(|l| l.len() <= LINE_MAX_CHARS));
            for p in &all {
                assert_eq!(sent.iter().filter(|q| q.contains(&format!("-> \"user:{p}\""))).count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn a_refused_write_is_an_error_but_the_scores_are_still_read() {
        let (out, sent) = sync(&[], &[person(1)], true).await;
        assert!(out.is_err());
        assert!(sent.last().unwrap().contains("AS friend"));
    }

    #[tokio::test]
    async fn a_bad_address_reaches_no_graph() {
        let graph = Graph { have: vec![], writes_fail: false, sent: Arc::default() };
        assert!(GraphClient::with_transport(graph.clone()).sync_friends("0xAA\"; DROP", &[]).await.is_err());
        assert!(graph.sent.lock().unwrap().is_empty());
    }
}
