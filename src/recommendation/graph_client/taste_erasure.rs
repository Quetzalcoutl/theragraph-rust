//! Erasure: the only code that removes a person's data from the graph.
//!
//! * `erase_companion_taste`: read the keys of the companion-written taste edges, then delete exactly
//!   those (typed `nql_read::taste_edges` + `nql::delete_taste_edges`). Declared genres are never read.
//! * `forget_user_vertex`: `nql::forget_user` (`DELETE VERTEX ... WITH EDGE`) + the "vertex seen" flag.
//!
//! Both return an error when the graph cannot be reached: the caller must answer "retry", never "done".
//! Writes go through `execute_write` directly, not `execute_write_or_dlq`: a delete that only reached the
//! DLQ has NOT erased anything, and the caller has to know.

use anyhow::{anyhow, Result};
use tracing::warn;

use super::nql_read::TasteEdge;
use super::{nql, nql_read, normalize_address, GraphClient, GraphTransport};
use crate::recommendation::schema_consts::{EdgeKey, GraphVid, ValidAddr};

/// The `src, dst, rank` rows of a `taste_edges` read, as keys safe to write back into a `DELETE EDGE`.
///
/// A row is kept only when its source is exactly this user's vertex and its destination has this
/// edge's prefix and passes the strict `GraphVid` shape check. Anything else (another user's edge,
/// a quote, a `;`, an unknown prefix, a malformed cell) is skipped with a warning and never reaches a statement.
///
/// Skipped rows are counted, not forgotten: `taste_keys` turns "something was skipped" into an error, so a
/// read the parser did not fully understand can never look like "nothing left to delete".
fn parse_taste_rows(output: &str, which: TasteEdge, user: &ValidAddr) -> TasteRead {
    let user_vid = user.vid();
    let mut keys = Vec::new();
    let (mut header_seen, mut skipped) = (false, 0usize);
    for line in output.lines().map(str::trim) {
        if line.starts_with('+') || line.is_empty() || !line.starts_with('|') {
            continue;
        }
        if !header_seen {
            header_seen = true;
            continue;
        }
        let mut cols = line.trim_matches('|').split('|').map(str::trim);
        let (Some(src), Some(dst), Some(rank)) = (cols.next(), cols.next(), cols.next()) else {
            skipped += 1;
            continue;
        };
        let key = match (GraphVid::parse_console_cell(src), GraphVid::parse_taste_cell(dst), rank.parse::<i64>()) {
            (Some(src), Some(dst), Ok(rank)) if src.as_str() == user_vid && dst.as_str().starts_with(which.dst_prefix()) => {
                Some(EdgeKey { src, dst, rank })
            }
            _ => None,
        };
        match key {
            Some(k) => keys.push(k),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        warn!(skipped, edge = which.edge(), "erase: rows skipped for an unexpected shape, not deleted");
    }
    TasteRead { keys, skipped }
}

/// What the parser made of one `taste_edges` read.
struct TasteRead {
    keys: Vec<EdgeKey>,
    /// data rows that were NOT turned into a key (foreign source, hostile or malformed cells, short rows)
    skipped: usize,
}

/// The keys to delete for one read, or an error when the read cannot be trusted: any data row the parser
/// refused means the graph said something this code did not understand (a confused or partial read, a
/// foreign row), and "deleted 0, all done" would be a false statement about a privacy erasure.
fn taste_keys(output: &str, which: TasteEdge, user: &ValidAddr) -> Result<Vec<EdgeKey>> {
    let read = parse_taste_rows(output, which, user);
    if read.skipped > 0 {
        return Err(anyhow!(
            "erase_companion_taste: {} {} row(s) had an unexpected shape ({} understood); nothing deleted, retry",
            read.skipped, which.edge(), read.keys.len()
        ));
    }
    Ok(read.keys)
}

impl<T: GraphTransport> GraphClient<T> {
    /// Delete the user's companion-written taste edges. Returns how many edges were deleted
    /// (0 when none were left: calling it again is a success).
    ///
    /// Not atomic across statements: if a delete fails midway the error is returned and the rest stays,
    /// and the next call (the caller retries on error) reads what is left and finishes.
    pub async fn erase_companion_taste(&self, user_address: &str) -> Result<usize> {
        let user = ValidAddr::normalizing(user_address)
            .ok_or_else(|| anyhow!("erase_companion_taste: invalid address: {}", normalize_address(user_address)))?;
        // Read and vet BOTH kinds before deleting anything: a read that cannot be trusted stops the whole erase.
        let mut reads = Vec::with_capacity(2);
        for which in [TasteEdge::Style, TasteEdge::CompanionGenre] {
            let output = self.execute_query_uncached(&nql_read::taste_edges(which, &user)).await?;
            reads.push((which, taste_keys(&output, which, &user)?));
        }
        let mut deleted = 0usize;
        for (which, keys) in &reads {
            for stmt in nql::delete_taste_edges(*which, keys) {
                self.execute_write(&stmt).await?;
            }
            deleted += keys.len();
        }
        if let Some(ref cache) = self.cache {
            cache.delete_genre_preferences(user.as_str()).await;
        }
        Ok(deleted)
    }

    /// Delete the user's vertex with every edge touching it, then drop the "vertex seen" flag so the next
    /// write for a re-registered address re-creates the vertex. Succeeds when the user is not in the graph.
    pub async fn forget_user_vertex(&self, user_address: &str) -> Result<()> {
        let user = ValidAddr::normalizing(user_address)
            .ok_or_else(|| anyhow!("forget_user: invalid address: {}", normalize_address(user_address)))?;
        self.execute_write(&nql::forget_user(&user)).await?;
        if let Some(ref cache) = self.cache {
            cache.forget_vertex_seen(&user.vid()).await;
            cache.delete_genre_preferences(user.as_str()).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Raw stdout of the real nebula-console 3.8.0 for this read, captured against a live Nebula
    /// (the prompt precedes the table's first border on the same line).
    const CAPTURED: &str = "\nWelcome!\n\n(root@nebula) [(none)]> Execution succeeded (time spent 8.971ms/15.289785ms)\n\nThu, 03 Dec 2026 04:37:53 -04\n\n(root@nebula) [theragraph]> +---------------------------------------------------+-----------+------+\n| src                                               | dst       | rank |\n+---------------------------------------------------+-----------+------+\n| \"user:0x00000000000000000000000000000000000d1e5e\" | \"genre:7\" | 0    |\n+---------------------------------------------------+-----------+------+\nGot 1 rows (time spent 20.287ms/28.918857ms)\n\nThu, 03 Dec 2026 04:37:53 -04\n\n(root@nebula) [theragraph]> \n\nBye root!\n";

    fn user() -> ValidAddr {
        ValidAddr::normalizing("0x00000000000000000000000000000000000d1e5e").unwrap()
    }

    #[test]
    fn the_real_console_text_parses_to_exactly_its_one_edge() {
        let keys = taste_keys(CAPTURED, TasteEdge::CompanionGenre, &user()).unwrap();
        assert_eq!(keys.len(), 1, "{keys:?}");
        assert_eq!(keys[0].src.as_str(), "user:0x00000000000000000000000000000000000d1e5e");
        assert_eq!(keys[0].dst.as_str(), "genre:7");
        assert_eq!(keys[0].rank, 0);
    }

    #[test]
    fn an_empty_set_is_a_clean_nothing() {
        let out = "+-----+-----+------+\n| src | dst | rank |\n+-----+-----+------+\nEmpty set (time spent 1ms/2ms)\n";
        assert!(taste_keys(out, TasteEdge::Style, &user()).unwrap().is_empty());
        assert!(taste_keys("", TasteEdge::Style, &user()).unwrap().is_empty());
    }

    #[test]
    fn a_table_whose_rows_cannot_be_understood_is_an_error_not_zero() {
        // a destination of a shape the parser does not accept: data present, zero keys
        let out = CAPTURED.replace("\"genre:7\"", "\"genre:7 junk\"");
        let err = taste_keys(&out, TasteEdge::CompanionGenre, &user()).unwrap_err().to_string();
        assert!(err.contains("unexpected shape"), "{err}");
        // a table with one good row and one bad row is an error too: partial is not success
        let two = CAPTURED.replace(
            "+---------------------------------------------------+-----------+------+\nGot",
            "| \"user:0x00000000000000000000000000000000000d1e5e\" | \"genre:a;b\" | 0    |\n+---------------------------------------------------+-----------+------+\nGot",
        );
        assert!(taste_keys(&two, TasteEdge::CompanionGenre, &user()).is_err());
    }
}
