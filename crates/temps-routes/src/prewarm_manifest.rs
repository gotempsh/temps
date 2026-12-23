// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The pre-warm manifest of a deployment (ADR-119 D3).
//!
//! An edge node that sees a host point at a deployment it has not warmed
//! asks for the deployment's immutable assets: the paths the deploy
//! recorded in `static_asset_cache`. The node fetches each from the backend
//! it already routes to, so the first visitor finds them cached. Nothing
//! here decides what is cacheable: the app's own headers still do, on the
//! node.
//!
//! Bounded: at most [`PREWARM_MAX_PATHS`] paths and [`PREWARM_MAX_BYTES`]
//! in total, smallest first, so a deployment with a large asset tree warms
//! its scripts and styles and leaves the rest to fill on demand.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};
use temps_core::worker_ingress::{
    PrewarmAsset, PrewarmManifest, PREWARM_MAX_ASSET_BYTES, PREWARM_MAX_BYTES, PREWARM_MAX_PATHS,
};
use temps_entities::{environments, nodes, static_asset_cache};
use thiserror::Error;
use tracing::{error, warn};

use crate::route_sync::{authenticate_node, RouteSyncAppState};

#[derive(Debug, Error)]
pub(crate) enum PrewarmManifestError {
    #[error(
        "Node {node_id} does not run an edge cache (it is not an edge node that takes direct \
         traffic), so it gets no pre-warm manifest for deployment {deployment_id}"
    )]
    NotAnEdge { node_id: i32, deployment_id: i32 },
    #[error(
        "Deployment {deployment_id} is not the live deployment of any environment, so node \
         {node_id} gets no pre-warm manifest for it"
    )]
    NotLive { node_id: i32, deployment_id: i32 },
    #[error(
        "Failed to {operation} for the pre-warm manifest of deployment {deployment_id} \
         (node {node_id}): {source}"
    )]
    Database {
        node_id: i32,
        deployment_id: i32,
        operation: &'static str,
        source: sea_orm::DbErr,
    },
}

/// Assets a browser does not fetch on a page view.
fn skipped(url_path: &str) -> bool {
    url_path.ends_with(".map")
}

/// The manifest for recorded assets, already ordered smallest first and
/// read one past the path limit. Applies the per-asset, path-count and
/// byte limits and says whether anything was left out.
fn build_manifest(deployment_id: i32, rows: Vec<static_asset_cache::Model>) -> PrewarmManifest {
    let mut assets = Vec::new();
    let mut total = 0i64;
    let mut truncated = false;
    for row in rows {
        if skipped(&row.url_path) {
            continue;
        }
        if row.size_bytes < 0 || row.size_bytes > PREWARM_MAX_ASSET_BYTES {
            truncated = true;
            continue;
        }
        if assets.len() >= PREWARM_MAX_PATHS
            || total.saturating_add(row.size_bytes) > PREWARM_MAX_BYTES
        {
            truncated = true;
            break;
        }
        total += row.size_bytes;
        assets.push(PrewarmAsset {
            // Recorded without the leading slash a request has.
            path: format!("/{}", row.url_path.trim_start_matches('/')),
            size_bytes: row.size_bytes,
        });
    }
    PrewarmManifest {
        deployment_id,
        assets,
        truncated,
    }
}

/// The pre-warm manifest `node` gets for `deployment_id`: only an edge node
/// that takes direct traffic, and only for a deployment that is live now.
pub(crate) async fn manifest_for<C: ConnectionTrait>(
    db: &C,
    node: &nodes::Model,
    deployment_id: i32,
) -> Result<PrewarmManifest, PrewarmManifestError> {
    let node_id = node.id;
    if !node.public_ingress_enabled
        || !temps_core::node_labels::is_edge_node(&node.role, &node.labels)
    {
        return Err(PrewarmManifestError::NotAnEdge {
            node_id,
            deployment_id,
        });
    }
    let database = |operation| {
        move |source| PrewarmManifestError::Database {
            node_id,
            deployment_id,
            operation,
            source,
        }
    };
    // Only what visitors are being sent to now: a superseded or unfinished
    // deployment is never fetched again.
    let live = environments::Entity::find()
        .filter(environments::Column::CurrentDeploymentId.eq(deployment_id))
        .filter(environments::Column::DeletedAt.is_null())
        .count(db)
        .await
        .map_err(database("check that the deployment is live"))?;
    if live == 0 {
        return Err(PrewarmManifestError::NotLive {
            node_id,
            deployment_id,
        });
    }
    // One row past the limit tells a full manifest from a truncated one.
    let rows = static_asset_cache::Entity::find()
        .filter(static_asset_cache::Column::DeploymentId.eq(deployment_id))
        .order_by_asc(static_asset_cache::Column::SizeBytes)
        .order_by_asc(static_asset_cache::Column::UrlPath)
        .limit(PREWARM_MAX_PATHS as u64 + 1)
        .all(db)
        .await
        .map_err(database("load the recorded static assets"))?;
    Ok(build_manifest(deployment_id, rows))
}

fn error_response(error: PrewarmManifestError) -> (StatusCode, String) {
    let status = match &error {
        PrewarmManifestError::NotAnEdge { .. } => StatusCode::FORBIDDEN,
        PrewarmManifestError::NotLive { .. } => StatusCode::NOT_FOUND,
        PrewarmManifestError::Database { .. } => StatusCode::INTERNAL_SERVER_ERROR,
    };
    match &error {
        PrewarmManifestError::Database { .. } => error!(%error, "pre-warm manifest failed"),
        PrewarmManifestError::NotAnEdge { .. } | PrewarmManifestError::NotLive { .. } => {
            warn!(%error, "pre-warm manifest refused")
        }
    }
    (
        status,
        status
            .canonical_reason()
            .unwrap_or("Request failed")
            .to_string(),
    )
}

/// `GET /internal/nodes/{node_id}/ingress/prewarm/{deployment_id}`, with
/// the node's own token.
pub async fn get_prewarm_manifest(
    State(state): State<Arc<RouteSyncAppState>>,
    headers: HeaderMap,
    Path((node_id, deployment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let node = authenticate_node(&state.db, &headers, node_id).await?;
    let manifest = manifest_for(state.db.as_ref(), &node, deployment_id)
        .await
        .map_err(error_response)?;
    Ok(Json(manifest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, Value};
    use std::collections::BTreeMap;

    fn asset(id: i32, url_path: &str, size_bytes: i64) -> static_asset_cache::Model {
        static_asset_cache::Model {
            id,
            url_path: url_path.to_string(),
            content_hash: format!("hash-{id}"),
            project_id: 1,
            environment_id: 2,
            deployment_id: 41,
            size_bytes,
            created_at: chrono::Utc::now(),
        }
    }

    fn count(n: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([("num_items".to_string(), Value::BigInt(Some(n)))])
    }

    fn node(role: &str, labels: serde_json::Value, public_ingress_enabled: bool) -> nodes::Model {
        let mut node = crate::route_sync::tests::test_node(public_ingress_enabled);
        node.id = 5;
        node.role = role.to_string();
        node.labels = labels;
        node.public_ingress_enabled = public_ingress_enabled;
        node
    }

    fn edge() -> nodes::Model {
        node(
            "worker",
            serde_json::json!({ "temps.sh/role": "edge" }),
            true,
        )
    }

    #[test]
    fn paths_get_the_leading_slash_a_request_has_and_source_maps_are_left_out() {
        let manifest = build_manifest(
            41,
            vec![
                asset(1, "_next/static/chunks/main-abc.js", 100),
                asset(2, "_next/static/chunks/main-abc.js.map", 900),
                asset(3, "/assets/index-def.css", 200),
            ],
        );
        assert_eq!(manifest.deployment_id, 41);
        assert!(!manifest.truncated);
        assert_eq!(
            manifest
                .assets
                .iter()
                .map(|asset| (asset.path.as_str(), asset.size_bytes))
                .collect::<Vec<_>>(),
            vec![
                ("/_next/static/chunks/main-abc.js", 100),
                ("/assets/index-def.css", 200),
            ]
        );
    }

    #[test]
    fn the_manifest_stops_at_the_path_and_byte_limits_and_says_so() {
        let many: Vec<_> = (0..PREWARM_MAX_PATHS as i32 + 1)
            .map(|index| asset(index, &format!("assets/{index}.js"), 1))
            .collect();
        let manifest = build_manifest(41, many);
        assert_eq!(manifest.assets.len(), PREWARM_MAX_PATHS);
        assert!(manifest.truncated);

        let each = PREWARM_MAX_ASSET_BYTES;
        let fit = (PREWARM_MAX_BYTES / each) as i32;
        let heavy: Vec<_> = (0..fit + 3)
            .map(|index| asset(index, &format!("media/{index}.woff2"), each))
            .collect();
        let manifest = build_manifest(41, heavy);
        assert_eq!(manifest.assets.len(), fit as usize);
        assert!(manifest.truncated);
        let total: i64 = manifest.assets.iter().map(|asset| asset.size_bytes).sum();
        assert!(total <= PREWARM_MAX_BYTES);

        let oversized = build_manifest(
            41,
            vec![
                asset(1, "assets/a.js", 10),
                asset(2, "media/film.mp4", PREWARM_MAX_ASSET_BYTES + 1),
                asset(3, "assets/negative.js", -1),
            ],
        );
        assert_eq!(oversized.assets.len(), 1);
        assert!(oversized.truncated);
    }

    #[tokio::test]
    async fn an_edge_gets_the_assets_of_a_live_deployment() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![count(1)]])
            .append_query_results([vec![
                asset(1, "_next/static/chunks/a.js", 10),
                asset(2, "_next/static/css/b.css", 20),
            ]])
            .into_connection();

        let manifest = manifest_for(&db, &edge(), 41).await.expect("manifest");

        assert_eq!(manifest.deployment_id, 41);
        assert_eq!(manifest.assets.len(), 2);
        assert_eq!(manifest.assets[0].path, "/_next/static/chunks/a.js");
        assert!(!manifest.truncated);
    }

    /// A legacy `role = "edge"` row is an edge too.
    #[tokio::test]
    async fn a_deployment_with_no_recorded_assets_gets_an_empty_manifest() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![count(1)]])
            .append_query_results([Vec::<static_asset_cache::Model>::new()])
            .into_connection();

        let manifest = manifest_for(&db, &node("edge", serde_json::json!({}), true), 41)
            .await
            .expect("manifest");

        assert!(manifest.assets.is_empty());
        assert!(!manifest.truncated);
    }

    /// A worker that is not an edge, or an edge that takes no direct
    /// traffic, runs no cache: refused before any query.
    #[tokio::test]
    async fn a_node_without_an_edge_cache_is_refused_without_a_query() {
        for node in [
            node("worker", serde_json::json!({}), true),
            node(
                "worker",
                serde_json::json!({ "temps.sh/role": "builder" }),
                true,
            ),
            node(
                "worker",
                serde_json::json!({ "temps.sh/role": "edge" }),
                false,
            ),
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
            let error = manifest_for(&db, &node, 41).await.expect_err("refused");
            assert!(
                matches!(
                    error,
                    PrewarmManifestError::NotAnEdge {
                        node_id: 5,
                        deployment_id: 41
                    }
                ),
                "{error}"
            );
            assert_eq!(error_response(error).0, StatusCode::FORBIDDEN);
            assert!(db.into_transaction_log().is_empty());
        }
    }

    #[tokio::test]
    async fn a_deployment_that_is_not_live_is_not_found_and_names_itself() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![count(0)]])
            .into_connection();

        let error = manifest_for(&db, &edge(), 77).await.expect_err("not live");

        assert!(error.to_string().contains("Deployment 77"), "{error}");
        assert!(error.to_string().contains("node 5"), "{error}");
        assert!(matches!(
            error,
            PrewarmManifestError::NotLive {
                node_id: 5,
                deployment_id: 77
            }
        ));
        assert_eq!(error_response(error).0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_database_failure_says_which_step_failed_and_for_what() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let error = manifest_for(&db, &edge(), 41).await.expect_err("failed");
        let message = error.to_string();
        assert!(
            message.contains("check that the deployment is live"),
            "{message}"
        );
        assert!(message.contains("deployment 41"), "{message}");
        assert!(message.contains("connection reset"), "{message}");
        // The node is told nothing about the database.
        let (status, body) = error_response(error);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!body.contains("connection reset"), "{body}");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![count(1)]])
            .append_query_errors([sea_orm::DbErr::Custom("timeout".to_string())])
            .into_connection();
        let error = manifest_for(&db, &edge(), 41).await.expect_err("failed");
        assert!(
            error
                .to_string()
                .contains("load the recorded static assets"),
            "{error}"
        );
    }
}
