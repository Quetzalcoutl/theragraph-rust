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
fn parse_taste_rows(output: &str, which: TasteEdge, user: &ValidAddr) -> Vec<EdgeKey> {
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
    keys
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
        let mut deleted = 0usize;
        for which in [TasteEdge::Style, TasteEdge::CompanionGenre] {
            let output = self.execute_query_uncached(&nql_read::taste_edges(which, &user)).await?;
            let keys = parse_taste_rows(&output, which, &user);
            for stmt in nql::delete_taste_edges(which, &keys) {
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
