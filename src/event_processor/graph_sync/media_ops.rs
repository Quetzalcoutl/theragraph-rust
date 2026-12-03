//! Media consumption operations: music listen.

use crate::recommendation::graph_client::{nql, GraphTransport};
use crate::recommendation::schema_consts::{EventId, PostId, ValidAddr};
use tracing::{info, instrument};

use super::{GraphSync, GraphSyncError};

impl<T: GraphTransport> GraphSync<T> {
    /// UPSERT the `music_listen` edge for a confirmed listen event (≥ 30s).
    ///
    /// Called from the Kafka event processor when a `MusicListened` event arrives.
    /// Accumulates duration_seconds and pct_played via geometric mean so loop
    /// listeners don't saturate the edge properties (Raph Levien / Carl Lerche).
    #[allow(dead_code)]
    #[instrument(skip(self), fields(op = "sync_music_listen", user = %user, token_id = %token_id))]
    pub async fn sync_music_listen(
        &self,
        token_id: &str,
        user: &str,
        event_id: &str,
        duration_seconds: u32,
        pct_played: f32,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_music_listen";

        let Some(user_id) = ValidAddr::strict(user) else {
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
        if duration_seconds == 0 {
            return Ok(());
        }

        self.with_retry(OP, || {
            self.inner_sync_music_listen(&post, &user_id, &event, duration_seconds, pct_played)
        }).await
    }

    #[allow(dead_code)]
    async fn inner_sync_music_listen(
        &self,
        post: &PostId,
        user: &ValidAddr,
        event: &EventId,
        duration_seconds: u32,
        pct_played: f32,
    ) -> Result<(), GraphSyncError> {
        const OP: &str = "sync_music_listen";
        let pct = pct_played.clamp(0.0, 1.0);
        // Geometric mean update for pct_played: new = sqrt(old * pct).
        // duration_seconds accumulates; pct_played converges toward the typical
        // completion rate rather than being dominated by the most recent play.
        let query = nql::music_listen((user, false), (post, false), event, duration_seconds, pct);

        self.run_write(OP, &query).await?;
        info!("GraphSync: music_listen edge written user={} post={}", user.as_str(), post.as_str());
        Ok(())
    }
}
