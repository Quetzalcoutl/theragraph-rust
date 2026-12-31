//! The creator's own listing terms, written onto the `post` vertex (`social_ops` writes the signals BETWEEN a person and a
//! post). See migration 26 (`theragraph-nebula/init/26-add-nft-listing-fields.ngql`).

use crate::recommendation::graph_client::{nql, GraphTransport};
use crate::recommendation::schema_consts::PostId;
use tracing::{info, instrument};

use super::{GraphSync, GraphSyncError};

impl<T: GraphTransport> GraphSync<T> {
    /// Update `price`/`max_copies` on an existing content's `post` vertex.
    ///
    /// Called for `ListingUpdated`: on a voucher's first redemption and on every later `updateListing`.
    /// `token_id` is the Postgres UUID (`nfts.id`), not the on-chain token id, so this lands on the vertex likes and
    /// purchases write to. The vertex is upserted first: nothing may have touched the work yet.
    /// Transient Nebula failures are retried up to 3 times with exponential backoff.
    #[instrument(skip(self), fields(op = "sync_listing_updated", token_id = %token_id))]
    pub async fn sync_listing_updated(
        &self,
        token_id: &str,
        price: f64,
        max_copies: i64,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_listing_updated";

        let Some(post) = PostId::parse(token_id) else {
            return Err(GraphSyncError::InvalidInput {
                operation: OP,
                detail: format!("token_id={token_id}"),
            });
        };

        self.with_retry(OP, || self.inner_sync_listing_updated(&post, price, max_copies))
            .await
    }

    async fn inner_sync_listing_updated(
        &self,
        post: &PostId,
        price: f64,
        max_copies: i64,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_listing_updated";
        let query = nql::post_listing(post, price, Some(max_copies));

        self.run_write(OP, &query).await?;
        info!(
            "GraphSync: listing_updated post={} price={} max_copies={}",
            post.as_str(), price, max_copies
        );
        Ok(())
    }
}
