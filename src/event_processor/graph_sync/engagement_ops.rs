//! Content engagement operations: bookmark, unbookmark, share.

use crate::recommendation::graph_client::{nql, GraphTransport};
use crate::recommendation::schema_consts::{EventId, PostId, ValidAddr};
use tracing::{info, instrument};

use super::{GraphSync, GraphSyncError};

impl<T: GraphTransport> GraphSync<T> {
    /// Insert a `bookmarked` edge from user → post.
    ///
    /// Uses `INSERT EDGE IF NOT EXISTS` — bookmarks are a toggle: re-bookmarking
    /// the same NFT should be a no-op. The matching unbookmark path is `sync_unbookmark`.
    #[instrument(skip(self), fields(op = "sync_bookmark", user = %user, token_id = %token_id))]
    pub async fn sync_bookmark(
        &self,
        token_id: &str,
        user: &str,
        tx_hash: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_bookmark";

        let Some(user) = ValidAddr::strict(user) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("user={user}"),
            });
        };
        let Some(post) = PostId::parse(token_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("token_id={token_id}"),
            });
        };
        let Some(event) = EventId::parse(tx_hash) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("tx_hash={tx_hash}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_bookmark(&post, &user, &event))
            .await
    }

    async fn inner_sync_bookmark(
        &self,
        post: &PostId,
        user: &ValidAddr,
        event: &EventId,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_bookmark";
        let query = nql::bookmarked((user, false), (post, false), event);

        self.run_write(OP, &query).await?;
        info!("GraphSync: bookmark edge written user={} post={}", user.as_str(), post.as_str());
        Ok(())
    }

    /// Delete the `bookmarked` edge on unbookmark.
    #[instrument(skip(self), fields(op = "sync_unbookmark", user = %user, token_id = %token_id))]
    pub async fn sync_unbookmark(
        &self,
        token_id: &str,
        user: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_unbookmark";

        let Some(user) = ValidAddr::strict(user) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("user={user}"),
            });
        };
        let Some(post) = PostId::parse(token_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("token_id={token_id}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_unbookmark(&post, &user))
            .await
    }

    async fn inner_sync_unbookmark(
        &self,
        post: &PostId,
        user: &ValidAddr,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_unbookmark";
        let query = nql::delete_bookmarked(user, post);
        self.run_write(OP, &query).await?;
        info!("GraphSync: bookmark edge deleted user={} post={}", user.as_str(), post.as_str());
        Ok(())
    }

    /// Insert a `shared` edge from user → post.
    ///
    /// Weight 1.5 — stronger signal than a like (1.0), weaker than a purchase (2.0).
    /// Uses `INSERT EDGE IF NOT EXISTS` so reconciler replays do not overwrite `shared_at`.
    #[instrument(skip(self), fields(op = "sync_share", user = %user, token_id = %token_id))]
    pub async fn sync_share(
        &self,
        token_id: &str,
        user: &str,
        tx_hash: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_share";

        let Some(user) = ValidAddr::strict(user) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("user={user}"),
            });
        };
        let Some(post) = PostId::parse(token_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("token_id={token_id}"),
            });
        };
        let Some(event) = EventId::parse(tx_hash) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("tx_hash={tx_hash}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_share(&post, &user, &event))
            .await
    }

    async fn inner_sync_share(
        &self,
        post: &PostId,
        user: &ValidAddr,
        event: &EventId,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_share";
        let query = nql::shared((user, false), (post, false), event);

        self.run_write(OP, &query).await?;
        info!("GraphSync: share edge written user={} post={}", user.as_str(), post.as_str());
        Ok(())
    }
}
