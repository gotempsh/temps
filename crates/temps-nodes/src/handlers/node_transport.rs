// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /nodes/transport`: which nodes are not on mutual TLS and whether the
//! shared join token is still accepted, each with the setting that closes it
//! (ADR-020, rollout phase B). The logic lives in
//! [`crate::services::node_transport`]; this handler checks the permission
//! and maps errors.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use temps_auth::{permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use tracing::error;

use crate::handlers::types::NodeAdminState;
use crate::services::node_transport::{node_transport_status, NodeTransportError};
pub use crate::services::node_transport::{
    NodeTransportCheck, NodeTransportNode, NodeTransportStatus,
};

fn problem(error: NodeTransportError) -> Problem {
    match error {
        NodeTransportError::Nodes { .. } => {
            error!(%error, "node transport: could not list the nodes");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Node Transport Unavailable")
                .with_detail(
                    "could not list the nodes to report how each one is reached; retry, and \
                     check the server logs if it persists",
                )
        }
        NodeTransportError::Settings { .. } => {
            error!(%error, "node transport: could not read the multi-node settings");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Node Transport Unavailable")
                .with_detail(
                    "could not read the multi-node settings to report node transport; retry, \
                     and check the server logs if it persists",
                )
        }
    }
}

/// How each node is reached and which join credentials are still accepted.
///
/// A node listed with `mtls: false` registered without a certificate. Both
/// checks report `configured: false` with the reason and the setting to
/// change until the cluster is in its hardened state, so a client can tell
/// "not hardened yet" from "nothing to do".
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/nodes/transport",
    operation_id = "NodeTransportStatusGet",
    responses(
        (status = 200, description = "Node transport status", body = NodeTransportStatus),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_node_transport(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<NodeAdminState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let status = node_transport_status(&state.node_service, &state.config_service)
        .await
        .map_err(problem)?;
    Ok(Json(status))
}

#[cfg(test)]
mod tests {
    use axum::routing::get;
    use axum::Router;
    use sea_orm::MockDatabase;

    use super::*;
    use crate::handlers::wireguard_mesh::admin_test_support::*;

    /// The route over `nodes_db`, with `settings` as the stored settings.
    fn app(nodes_db: MockDatabase, settings: Option<temps_config::AppSettings>) -> Router {
        let state = node_admin_state(Arc::new(nodes_db.into_connection()));
        let mut state = Arc::into_inner(state).expect("the only reference");
        state.config_service = match settings {
            Some(settings) => config_service(settings),
            None => config_service_on(
                mock_db().append_query_errors([sea_orm::DbErr::Custom("connection reset".into())]),
            ),
        };
        Router::new()
            .route("/nodes/transport", get(get_node_transport))
            .with_state(Arc::new(state))
    }

    fn settings(require_mtls: bool, legacy_token: bool) -> temps_config::AppSettings {
        let mut settings = temps_config::AppSettings::default();
        settings.multi_node.require_mtls = require_mtls;
        settings.multi_node.legacy_shared_token_enabled = legacy_token;
        settings.multi_node.join_token_hash = legacy_token.then(|| "hash".to_string());
        settings
    }

    #[tokio::test]
    async fn node_transport_requires_authentication() {
        let (status, _, problem) = send(
            app(mock_db(), Some(settings(true, false))),
            "GET",
            "/nodes/transport",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(problem["title"], "Authentication Required");
    }

    #[tokio::test]
    async fn node_transport_needs_settings_read() {
        // No query is queued: the guard answers before anything is read.
        let (status, _, problem) = send(
            app(mock_db(), Some(settings(true, false))),
            "GET",
            "/nodes/transport",
            None,
            Some(outsider()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert_eq!(problem["title"], "Insufficient Permissions");
    }

    #[tokio::test]
    async fn a_reader_sees_which_nodes_are_not_on_mutual_tls_and_what_fixes_it() {
        let plain = temps_entities::nodes::Model {
            address: "http://10.100.0.2:3100".to_string(),
            ..node(2, "worker-b", "t")
        };
        let db = mock_db().append_query_results([vec![node(1, "worker-a", "t"), plain]]);
        let (status, _, body) = send(
            app(db, Some(settings(false, true))),
            "GET",
            "/nodes/transport",
            None,
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["mtls"]["configured"], false);
        assert_eq!(body["mtls"]["setting"], "multi_node.require_mtls");
        assert_eq!(body["mtls"]["value"], false);
        assert_eq!(body["mtls"]["hardened_value"], true);
        assert_eq!(body["mtls"]["setup_path"], "/settings/nodes");
        assert!(
            body["mtls"]["reason"]
                .as_str()
                .is_some_and(|r| r.starts_with("1 of 2 nodes is not on mutual TLS: worker-b.")),
            "{body}"
        );
        assert_eq!(body["shared_join_token"]["configured"], false);
        assert_eq!(
            body["shared_join_token"]["setting"],
            "multi_node.legacy_shared_token_enabled"
        );
        assert_eq!(body["has_shared_join_token"], true);
        assert_eq!(
            body["nodes"],
            serde_json::json!([
                {"node_id": 1, "name": "worker-a", "role": "worker", "status": "active", "mtls": true},
                {"node_id": 2, "name": "worker-b", "role": "worker", "status": "active", "mtls": false},
            ])
        );
        // Nothing that authenticates a node leaves with the report.
        let text = body.to_string();
        assert!(
            !text.contains("token_hash") && !text.contains("\"hash\""),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_hardened_cluster_reports_nothing_to_fix() {
        let db = mock_db().append_query_results([vec![node(1, "worker-a", "t")]]);
        let (status, _, body) = send(
            app(db, Some(settings(true, false))),
            "GET",
            "/nodes/transport",
            None,
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for check in ["mtls", "shared_join_token"] {
            assert_eq!(body[check]["configured"], true, "{check}");
            assert_eq!(body[check]["reason"], serde_json::Value::Null, "{check}");
            assert_eq!(
                body[check]["setup_path"],
                serde_json::Value::Null,
                "{check}"
            );
        }
    }

    #[tokio::test]
    async fn unreadable_nodes_or_settings_are_a_500_problem_not_a_clean_report() {
        // The node list fails.
        let db = mock_db().append_query_errors([sea_orm::DbErr::Custom("connection reset".into())]);
        let (status, _, problem) = send(
            app(db, Some(settings(true, false))),
            "GET",
            "/nodes/transport",
            None,
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem["title"], "Node Transport Unavailable");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|d| d.contains("list the nodes")),
            "{problem}"
        );
        assert!(
            !problem.to_string().contains("connection reset"),
            "{problem}"
        );

        // The nodes are listed, the settings cannot be read.
        let db = mock_db().append_query_results([vec![node(1, "worker-a", "t")]]);
        let (status, _, problem) = send(
            app(db, None),
            "GET",
            "/nodes/transport",
            None,
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|d| d.contains("multi-node settings")),
            "{problem}"
        );
    }
}
