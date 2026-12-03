//! Social graph operations: follow, unfollow, like, unlike, comment, purchase.

use crate::recommendation::graph_client::{map_reaction_weight, nql, GraphTransport};
use crate::recommendation::schema_consts::{
    CommentPreview, EventId, PostId, ReactionType, ValidAddr,
};
use tracing::{info, instrument};

use super::{GraphSync, GraphSyncError};

impl<T: GraphTransport> GraphSync<T> {
    /// Upsert user vertices and insert a `follows` edge.
    ///
    /// Transient Nebula failures are retried up to 3 times with exponential backoff.
    #[instrument(skip(self), fields(op = "sync_follow", follower = %follower, target = %target))]
    pub async fn sync_follow(
        &self,
        follower: &str,
        target: &str,
        tx_hash: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_follow";

        let (Some(follower), Some(target)) = (ValidAddr::strict(follower), ValidAddr::strict(target)) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("follower={follower} target={target}"),
            });
        };
        let Some(event) = EventId::parse(tx_hash) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("tx_hash={tx_hash}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_follow(&follower, &target, &event))
            .await
    }

    async fn inner_sync_follow(
        &self,
        follower: &ValidAddr,
        target: &ValidAddr,
        event: &EventId,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_follow";

        let query = nql::follows((follower, false), (target, false), event);

        self.run_write(OP, &query).await?;
        info!("GraphSync: follows edge written {} -> {}", follower.as_str(), target.as_str());
        Ok(())
    }

    /// Delete the `follows` edge on unfollow.
    ///
    /// Transient Nebula failures are retried up to 3 times with exponential backoff.
    #[instrument(skip(self), fields(op = "sync_unfollow", follower = %follower, target = %target))]
    pub async fn sync_unfollow(
        &self,
        follower: &str,
        target: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_unfollow";

        let (Some(follower), Some(target)) = (ValidAddr::strict(follower), ValidAddr::strict(target)) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("follower={follower} target={target}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_unfollow(&follower, &target)).await
    }

    async fn inner_sync_unfollow(
        &self,
        follower: &ValidAddr,
        target: &ValidAddr,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_unfollow";
        let query = nql::delete_follows(follower, target);
        self.run_write(OP, &query).await
    }

    /// Upsert user + post vertices and insert a `likes` edge.
    ///
    /// Transient Nebula failures are retried up to 3 times with exponential backoff.
    #[instrument(skip(self), fields(op = "sync_like", user = %user, token_id = %token_id))]
    pub async fn sync_like(
        &self,
        contract: &str,
        token_id: &str,
        user: &str,
        tx_hash: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_like";

        let Some(user) = ValidAddr::strict(user) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("user={user}"),
            });
        };
        let Some(event) = EventId::parse(tx_hash) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("tx_hash={tx_hash}"),
            });
        };
        let Some(post) = PostId::parse(token_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("contract={contract} token_id={token_id}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_like(&post, &user, &event))
            .await
    }

    async fn inner_sync_like(
        &self,
        post: &PostId,
        user: &ValidAddr,
        event: &EventId,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_like";

        let reaction = ReactionType::like();
        let weight = map_reaction_weight(reaction.as_str());
        let query = nql::likes((user, false), (post, false), event, &reaction, weight);

        self.run_write(OP, &query).await?;
        info!("GraphSync: like edge written user={} post={}", user.as_str(), post.as_str());
        Ok(())
    }

    /// Insert a `comments_on` edge.
    ///
    /// `comment_preview` is filtered to alphanumeric + space and capped at 120 chars.
    ///
    /// Transient Nebula failures are retried up to 3 times with exponential backoff.
    #[instrument(skip(self), fields(op = "sync_comment", user = %user, token_id = %token_id))]
    pub async fn sync_comment(
        &self,
        token_id: &str,
        user: &str,
        event_id: &str,
        comment_preview: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_comment";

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
        let Some(event) = EventId::parse(event_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("event_id={event_id}"),
            });
        };
        let preview = CommentPreview::sanitize(comment_preview);

        self.with_retry(OP, || self.inner_sync_comment(&post, &user, &event, &preview))
        .await
    }

    async fn inner_sync_comment(
        &self,
        post: &PostId,
        user: &ValidAddr,
        event: &EventId,
        preview: &CommentPreview,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_comment";

        let query = nql::comments_on((user, false), (post, false), event, preview, true);

        self.run_write(OP, &query).await?;
        info!("GraphSync: comment edge written user={} post={}", user.as_str(), post.as_str());
        Ok(())
    }

    /// Delete the `likes` edge on unlike.
    ///
    /// Transient Nebula failures are retried up to 3 times with exponential backoff.
    #[instrument(skip(self), fields(op = "sync_unlike", user = %user, token_id = %token_id))]
    pub async fn sync_unlike(
        &self,
        contract: &str,
        token_id: &str,
        user: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_unlike";

        let Some(user) = ValidAddr::strict(user) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("user={user}"),
            });
        };
        let Some(post) = PostId::parse(token_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("contract={contract} token_id={token_id}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_unlike(&post, &user))
            .await
    }

    async fn inner_sync_unlike(
        &self,
        post: &PostId,
        user: &ValidAddr,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_unlike";

        let query = nql::delete_likes(user, post);

        self.run_write(OP, &query).await?;
        info!("GraphSync: unlike edge deleted user={} post={}", user.as_str(), post.as_str());
        Ok(())
    }

    /// Write a purchase (copy) edge to the graph.
    ///
    /// MIGRATION 15: writes to BOTH `likes` (reaction_type="purchase") AND the
    /// dedicated `purchases` edge type. MIGRATION 26 (2026-09-13, lazy-mint
    /// economy): also increments `copies_minted` on the original content's
    /// `post` vertex in the same nGQL batch — `token_id` here is the *original*
    /// content's VID (see call site's VID-FIX comment), not the new copy's.
    /// Transient Nebula failures are retried up to 3 times with exponential
    /// backoff.
    #[instrument(skip(self), fields(op = "sync_purchase", buyer = %buyer, token_id = %token_id))]
    pub async fn sync_purchase(
        &self,
        contract: &str,
        token_id: &str,
        buyer: &str,
        tx_hash: &str,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_purchase";

        let Some(buyer) = ValidAddr::strict(buyer) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("buyer={buyer}"),
            });
        };
        let Some(event) = EventId::parse(tx_hash) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("tx_hash={tx_hash}"),
            });
        };
        let Some(post) = PostId::parse(token_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("contract={contract} token_id={token_id}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_purchase(&post, &buyer, &event))
        .await
    }

    async fn inner_sync_purchase(
        &self,
        post: &PostId,
        buyer: &ValidAddr,
        event: &EventId,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_purchase";
        let weight = map_reaction_weight(ReactionType::purchase().as_str());
        let query = nql::purchase_batch((buyer, false), (post, false), event, weight);

        self.run_write(OP, &query).await?;
        info!("GraphSync: purchase edge written buyer={} post={}", buyer.as_str(), post.as_str());
        Ok(())
    }
}
