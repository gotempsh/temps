// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /host-policy`: what each machine's host policy file refuses
//! (ADR-135), read-only.
//!
//! There is no write route, by design: the file is changed by someone with a
//! shell on the machine, and an API that could change it would be governed
//! by the credential it exists to survive.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::Serialize;
use temps_auth::{permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_host_policy::HOST_POLICY_CHANGE_INSTRUCTIONS;
use utoipa::ToSchema;

use crate::handlers::types::NodeAdminState;
use crate::services::host_policy_overview::{
    CapabilityStatus, HostPolicyOverview, HostPolicyOverviewError, HostPolicyOverviewService,
    MachineHostPolicy,
};

impl From<HostPolicyOverviewError> for Problem {
    fn from(error: HostPolicyOverviewError) -> Self {
        match error {
            HostPolicyOverviewError::Database { .. } | HostPolicyOverviewError::Audit { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Host Policy Unavailable")
                    .with_detail(error.to_string())
            }
        }
    }
}

/// One machine's host policy.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostPolicyMachineResponse {
    /// The worker's node ID; absent for the control plane.
    pub node_id: Option<i32>,
    /// `control-plane`, or the worker's name.
    pub node: String,
    /// `false` when the worker's agent advertises no host policy (it is older
    /// than the file): what it refuses is unknown, not "nothing".
    pub reported: bool,
    /// Capabilities the machine refuses.
    #[schema(example = json!(["container_exec"]))]
    pub denied_capabilities: Vec<String>,
    /// Compose checks no project can disable there, or `["all"]`.
    #[schema(example = json!(["privileged", "docker_socket"]))]
    pub pinned_compose_checks: Vec<String>,
}

impl From<MachineHostPolicy> for HostPolicyMachineResponse {
    fn from(machine: MachineHostPolicy) -> Self {
        Self {
            node_id: machine.node_id,
            node: machine.node,
            reported: machine.reported,
            denied_capabilities: machine.policy.denied_capabilities,
            pinned_compose_checks: machine.policy.pinned_compose_checks,
        }
    }
}

/// One capability of the catalog across every machine, in the shape of the
/// other capability endpoints: whether it is denied, why, and where.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostCapabilityStatusResponse {
    /// The name used in the policy file, e.g. `container_exec`.
    pub name: String,
    /// A short label for the console.
    pub label: String,
    /// What a machine that denies it refuses.
    pub refuses: String,
    /// Whether this version of Temps enforces it. A file that denies a
    /// capability this version does not enforce stops the process from
    /// starting, so only these can be denied.
    pub enforced: bool,
    /// Whether this control plane's own file denies it.
    pub denied: bool,
    /// Why it is unavailable or restricted, and how to change it.
    pub reason: Option<String>,
    /// Every machine that denies it, the control plane first.
    pub nodes: Vec<String>,
}

impl From<CapabilityStatus> for HostCapabilityStatusResponse {
    fn from(status: CapabilityStatus) -> Self {
        Self {
            name: status.capability.as_str().to_string(),
            label: status.capability.label().to_string(),
            refuses: status.capability.refuses().to_string(),
            enforced: status.enforced,
            denied: status.denied,
            reason: status.reason,
            nodes: status.nodes,
        }
    }
}

/// What each machine refuses whatever the API is asked.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostPolicyResponse {
    /// This control plane's policy, from the file it read at startup.
    pub control_plane: HostPolicyMachineResponse,
    /// Each worker's policy, as its agent advertises it.
    pub nodes: Vec<HostPolicyMachineResponse>,
    /// Each catalog capability across all machines.
    pub capabilities: Vec<HostCapabilityStatusResponse>,
    /// How an operator changes a machine's policy: it cannot be done here.
    pub change_instructions: String,
}

impl From<HostPolicyOverview> for HostPolicyResponse {
    fn from(overview: HostPolicyOverview) -> Self {
        Self {
            control_plane: overview.control_plane.into(),
            nodes: overview.nodes.into_iter().map(Into::into).collect(),
            capabilities: overview.capabilities.into_iter().map(Into::into).collect(),
            change_instructions: HOST_POLICY_CHANGE_INSTRUCTIONS.to_string(),
        }
    }
}

/// What each machine's host policy file refuses. Read-only: the file is
/// edited on the machine and takes effect when Temps restarts there.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/host-policy",
    operation_id = "get_host_policy",
    responses(
        (status = 200, description = "Each machine's host policy and each capability's status", body = HostPolicyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The nodes could not be read")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_host_policy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<NodeAdminState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let service = HostPolicyOverviewService::new(
        state.db.clone(),
        state.host_policy.clone(),
        state.audit_service.clone(),
    );
    Ok(Json(HostPolicyResponse::from(service.overview().await?)))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use std::collections::BTreeMap;

    use super::*;
    use crate::handlers::wireguard_mesh::admin_test_support::*;
    use temps_host_policy::{ComposePins, HostCapability, HostPolicy, LocalHostPolicy};

    fn app(db: sea_orm::MockDatabase, host_policy: LocalHostPolicy) -> axum::Router {
        let Ok(mut state) = Arc::try_unwrap(node_admin_state(Arc::new(db.into_connection())))
        else {
            panic!("the test state has one owner");
        };
        state.host_policy = host_policy;
        crate::handlers::nodes::configure_admin_routes().with_state(Arc::new(state))
    }

    fn worker_row() -> BTreeMap<String, sea_orm::Value> {
        BTreeMap::from([
            ("id".to_string(), sea_orm::Value::Int(Some(3))),
            (
                "name".to_string(),
                sea_orm::Value::String(Some(Box::new("worker-1".to_string()))),
            ),
            (
                "host_policy".to_string(),
                sea_orm::Value::Json(Some(Box::new(serde_json::json!({
                    "denied_capabilities": ["container_exec"],
                    "pinned_compose_checks": ["privileged"]
                })))),
            ),
        ])
    }

    #[tokio::test]
    async fn reading_the_host_policy_needs_settings_read() {
        let (status, _, _) = send(
            app(mock_db(), LocalHostPolicy::unrestricted()),
            "GET",
            "/host-policy",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = send(
            app(mock_db(), LocalHostPolicy::unrestricted()),
            "GET",
            "/host-policy",
            None,
            Some(outsider()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// The nodes cannot be read: Problem Details, naming what failed, and
    /// not a page that shows the control plane alone as if there were no
    /// workers.
    #[tokio::test]
    async fn a_failed_node_read_is_a_500_problem() {
        let db =
            mock_db().append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())]);
        let (status, headers, body) = send(
            app(db, LocalHostPolicy::unrestricted()),
            "GET",
            "/host-policy",
            None,
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(
            headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/problem+json")
        );
        assert_eq!(body["type"], "about:blank", "{body}");
        assert_eq!(body["title"], "Host Policy Unavailable");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("read the nodes' advertised host policies"),
            "{detail}"
        );
        assert!(body.get("control_plane").is_none(), "{body}");
    }

    #[tokio::test]
    async fn the_host_policy_of_every_machine_is_reported_with_the_reason() {
        let db = mock_db().append_query_results([vec![worker_row()]]);
        let control_plane = LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
            [HostCapability::SelfUpdate],
            ComposePins::default(),
        )));
        let (status, _, body) = send(
            app(db, control_plane),
            "GET",
            "/host-policy",
            None,
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["control_plane"]["node"], "control-plane");
        assert_eq!(
            body["control_plane"]["denied_capabilities"],
            serde_json::json!(["self_update"])
        );
        assert_eq!(body["nodes"][0]["node"], "worker-1");
        assert_eq!(body["nodes"][0]["reported"], true);
        assert_eq!(
            body["nodes"][0]["pinned_compose_checks"],
            serde_json::json!(["privileged"])
        );
        let capabilities = body["capabilities"].as_array().unwrap();
        let named = |name: &str| {
            capabilities
                .iter()
                .find(|capability| capability["name"] == name)
                .unwrap()
                .clone()
        };
        let update = named("self_update");
        assert_eq!(update["denied"], true);
        assert!(update["reason"].as_str().unwrap().contains("restart Temps"));
        let exec = named("container_exec");
        assert_eq!(exec["denied"], false);
        assert_eq!(exec["nodes"], serde_json::json!(["worker-1"]));
        assert!(body["change_instructions"]
            .as_str()
            .unwrap()
            .contains("host policy file"));
    }
}
