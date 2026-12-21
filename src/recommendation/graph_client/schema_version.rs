//! The startup schema-version gate: the code and the Nebula cluster must agree on `NEBULA_SCHEMA_VERSION` before the service takes traffic.

use std::sync::Arc;
use tracing::{info, warn};

use super::GraphTraversal;

/// NASA-4: Read the `schema_meta` vertex from Nebula and compare its `version`
/// property to `NEBULA_SCHEMA_VERSION`.
///
/// Returns `Ok(())` when versions match or Nebula is unreachable (circuit open).
/// Returns `Err(...)` when the version is explicitly wrong — startup must abort
/// unless `NEBULA_SKIP_VERSION_CHECK=true` is set by a human operator.
///
/// Missing vertex (fresh cluster, `schema_meta` TAG not yet applied) → `Ok(())`
/// with a WARN so a first-boot without the TAG doesn't block startup.
pub async fn check_nebula_schema_version(
    graph: &Arc<dyn GraphTraversal>,
) -> anyhow::Result<()> {
    use crate::recommendation::schema_consts::{parse_schema_version_table, NEBULA_SCHEMA_VERSION};

    let output = match graph.write_stmt(&super::nql_read::schema_meta_version()).await {
        Ok(o) => o,
        Err(e) => {
            // Nebula unreachable (circuit open or not yet available): let the
            // circuit-breaker handle recovery. Don't block startup.
            warn!(
                "⚠️ Nebula schema version check skipped — Nebula unreachable: {}. \
                 Verify schema manually before serving traffic.",
                e
            );
            return Ok(());
        }
    };

    let nebula_version: Option<u32> = parse_schema_version_table(&output);

    match nebula_version {
        Some(v) if v == NEBULA_SCHEMA_VERSION => {
            info!(
                "✅ Nebula schema version {} matches expected (NEBULA_SCHEMA_VERSION={})",
                v, NEBULA_SCHEMA_VERSION
            );
            Ok(())
        }
        Some(v) => {
            anyhow::bail!(
                "Nebula schema version mismatch — DB has v{}, code expects v{}. \
                 Apply pending migrations in theragraph-nebula/init/ then restart. \
                 See RUNBOOK.md § 'Schema version check fires'.",
                v, NEBULA_SCHEMA_VERSION
            )
        }
        None => {
            // schema_meta vertex absent: fresh cluster or migration 16 not yet applied.
            // Warn but allow startup — operators can apply migration 16 online.
            warn!(
                "⚠️ schema_meta vertex not found in Nebula (expected version {}). \
                 Re-run init-entrypoint.sh to write it. \
                 Set NEBULA_SKIP_VERSION_CHECK=true to silence this warning.",
                NEBULA_SCHEMA_VERSION
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod schema_version_fetch_tests {
    use super::*;
    use crate::recommendation::graph_client::test_support::CannedTransport;
    use crate::recommendation::graph_client::GraphClient;

    #[tokio::test]
    async fn golden_schema_version_fetch_statement() {
        let (t, log) = CannedTransport::new("");
        let graph: Arc<dyn GraphTraversal> = Arc::new(GraphClient::with_transport(t));
        check_nebula_schema_version(&graph).await.unwrap();
        assert_eq!(
            log.lock().unwrap().clone(),
            vec!["USE theragraph; FETCH PROP ON schema_meta \"schema_meta\" YIELD properties(vertex).version AS version;".to_string()]
        );
    }
}
