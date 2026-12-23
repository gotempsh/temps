// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Approving the scheduling labels a worker asks for (ADR-124).

use std::sync::Arc;

use axum::extract::{Extension, Path, State};
use axum::{response::IntoResponse, Json};
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, RequestMetadata};
use tracing::error;
use utoipa::ToSchema;

use crate::handlers::audit::NodeLabelsChangedAudit;
use crate::handlers::types::NodeAdminState;

#[derive(Debug, Deserialize, ToSchema)]
pub struct ApproveNodeLabelsRequest {
    /// The node's `reported_labels` as they were shown. The approval is refused
    /// when the node asks for anything else by now.
    pub labels: serde_json::Value,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ApproveNodeLabelsResponse {
    pub node_id: i32,
    /// The labels the node has now.
    pub labels: serde_json::Value,
}

#[utoipa::path(
    tag = "Nodes", post, path = "/internal/nodes/{node_id}/labels/approve",
    operation_id = "admin_approve_node_labels",
    params(("node_id" = i32, Path, description = "Worker node ID")),
    request_body = ApproveNodeLabelsRequest,
    responses((status = 200, body = ApproveNodeLabelsResponse, description = "The node has the labels it asked for"),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "Missing the settings:write permission"),
        (status = 404, description = "Node not found"),
        (status = 409, description = "The node does not ask for these labels any more; nothing was changed"),
        (status = 500, description = "The labels could not be saved")),
    security(("bearer_auth" = []))
)]
/// Give a worker the scheduling labels it asks for. A worker that joined keeps
/// its labels until then, whatever its heartbeat reports. Workloads already on
/// the node stay there; the labels decide future placements.
pub async fn approve_node_labels(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<NodeAdminState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(node_id): Path<i32>,
    Json(request): Json<ApproveNodeLabelsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let approved = state
        .node_service
        .approve_labels(node_id, &request.labels)
        .await?;
    let audit = NodeLabelsChangedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        node_id,
        node_name: approved.node.name.clone(),
        changes: approved.changes.changes,
        omitted: approved.changes.omitted,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(node_id, %error, "node labels changed but audit record failed");
    }
    Ok(Json(ApproveNodeLabelsResponse {
        node_id,
        labels: approved.node.labels,
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;
    use crate::handlers::wireguard_mesh::admin_test_support::*;

    const URI: &str = "/internal/nodes/1/labels/approve";

    fn app(db: sea_orm::MockDatabase) -> (axum::Router, Arc<RecordingAuditLogger>) {
        let Ok(mut state) = Arc::try_unwrap(node_admin_state(Arc::new(db.into_connection())))
        else {
            panic!("the test state has one owner");
        };
        let audit = Arc::new(RecordingAuditLogger::default());
        state.audit_service = audit.clone();
        let router = crate::handlers::nodes::configure_admin_routes().with_state(Arc::new(state));
        (router, audit)
    }

    fn node(
        labels: serde_json::Value,
        reported: Option<serde_json::Value>,
    ) -> temps_entities::nodes::Model {
        serde_json::from_value(json!({
            "id": 1, "name": "worker-1", "token_hash": "unused", "token_encrypted": null,
            "address": "https://10.100.0.9:3100", "private_address": "10.100.0.9",
            "role": "worker", "status": "active", "labels": labels,
            "reported_labels": reported, "capacity": {},
            "dns_resolver_consecutive_failures": 0, "public_ingress_enabled": false,
            "public_ingress_unsupported_reasons": [],
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
        }))
        .expect("a node")
    }

    #[tokio::test]
    async fn approving_labels_needs_settings_write() {
        let body = Some(json!({ "labels": {} }));
        let (status, _, _) = send(app(mock_db()).0, "POST", URI, body.clone(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for caller in [settings_reader(), outsider()] {
            let (status, _, problem) =
                send(app(mock_db()).0, "POST", URI, body.clone(), Some(caller)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        }
    }

    #[tokio::test]
    async fn approving_gives_the_node_what_it_asks_for_and_is_audited() {
        let wanted = json!({ "temps.sh/role": "dedicated" });
        let waiting = node(json!({}), Some(wanted.clone()));
        let approved = node(wanted.clone(), None);
        let db = mock_db().append_query_results([vec![waiting], vec![approved]]);
        let (router, audit) = app(db);
        let (status, _, body) = send(
            router,
            "POST",
            URI,
            Some(json!({ "labels": wanted.clone() })),
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "node_id": 1, "labels": wanted }));
        let [record] = audit.records().try_into().expect("one record");
        assert_eq!(record.operation, "NODE_LABELS_CHANGED");
        assert_eq!(record.ip_address.as_deref(), Some(CLIENT_IP));
        assert!(record.body.contains("dedicated"), "{}", record.body);
    }

    #[tokio::test]
    async fn labels_the_node_does_not_ask_for_any_more_are_a_conflict() {
        let waiting = node(json!({}), Some(json!({ "tier": "secret" })));
        let db = mock_db().append_query_results([vec![waiting]]);
        let (router, audit) = app(db);
        let (status, _, problem) = send(
            router,
            "POST",
            URI,
            Some(json!({ "labels": { "region": "us" } })),
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{problem}");
        assert_eq!(problem["title"], "Label Request Changed");
        assert!(audit.records().is_empty());
    }

    #[tokio::test]
    async fn approving_labels_of_a_missing_node_is_a_404() {
        let db = mock_db().append_query_results([Vec::<temps_entities::nodes::Model>::new()]);
        let (status, _, problem) = send(
            app(db).0,
            "POST",
            URI,
            Some(json!({ "labels": {} })),
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    }
}
