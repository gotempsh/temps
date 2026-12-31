// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /platform/topology`: which roles this installation runs on which
//! machines, for the Worker Nodes page and the CLI (ADR-134).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use temps_auth::{permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem, ProblemDetails};
use utoipa::OpenApi;

use crate::services::topology::{
    ControlPlaneMachine, ControlPlaneWorkloads, DatabaseAddressKind, KeyMaterialLocation,
    ProxyMachine, PublicProxyPlacement, TopologyError, TopologyLayout, TopologyRole,
    TopologyService, TopologyStatus, WorkerRoles,
};

pub struct TopologyAppState {
    pub topology_service: Arc<TopologyService>,
}

impl From<TopologyError> for Problem {
    fn from(error: TopologyError) -> Self {
        match error {
            TopologyError::Database { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Topology Status Unavailable")
                    .with_detail(error.to_string())
            }
        }
    }
}

/// Which roles this installation runs on which machines.
///
/// States where the console, the public proxy, the installation key and the
/// database credentials are, and whether applications and builds are placed on
/// that same machine. It reports the placement policy; it does not check what
/// already runs there. Always present, in every profile and with no worker
/// joined: a single machine is a layout too.
#[utoipa::path(
    tag = "Platform",
    get,
    path = "/platform/topology",
    responses(
        (status = 200, description = "The roles each machine runs", body = TopologyStatus),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "The nodes could not be read", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_topology(
    State(state): State<Arc<TopologyAppState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<TopologyStatus>, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(state.topology_service.status().await?))
}

pub fn configure_routes() -> Router<Arc<TopologyAppState>> {
    Router::new().route("/platform/topology", get(get_topology))
}

#[derive(OpenApi)]
#[openapi(
    paths(get_topology),
    // The "Platform" tag is declared once, by the platform information
    // document; declaring it here too would list it twice when merged.
    components(schemas(
        TopologyStatus,
        TopologyLayout,
        TopologyRole,
        ControlPlaneMachine,
        KeyMaterialLocation,
        DatabaseAddressKind,
        ControlPlaneWorkloads,
        PublicProxyPlacement,
        ProxyMachine,
        WorkerRoles
    ))
)]
pub struct TopologyApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::wireguard_mesh::admin_test_support::{outsider, settings_reader};
    use axum::body::Body;
    use axum::http::Request;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, Value};
    use std::collections::BTreeMap;
    use temps_core::topology::{ControlPlaneProcess, DatabaseAddress, KeyMaterialSource};
    use temps_core::LocalWorkloadPolicy;
    use tower::ServiceExt;

    fn worker_row(labels: serde_json::Value) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([
            ("id", Value::from(0)),
            ("role", Value::from("worker")),
            ("status", Value::from("active")),
            ("labels", Value::from(labels)),
            ("public_ingress_enabled", Value::from(false)),
            ("last_heartbeat", Value::from(chrono::Utc::now())),
            ("architecture", Value::from("linux/amd64")),
            ("private_address", Value::from("10.100.0.2")),
            ("mesh_wg_address", Value::from(None::<String>)),
            ("capacity", Value::from(serde_json::json!({}))),
        ])
    }

    fn app(db: MockDatabase, policy: LocalWorkloadPolicy) -> Router {
        let process = ControlPlaneProcess {
            serves_public_traffic: true,
            key_material: Some(KeyMaterialSource::DataDirectory),
            database: Some(DatabaseAddress::Local),
            hostname: Some("plane-1".to_string()),
        };
        configure_routes().with_state(Arc::new(TopologyAppState {
            topology_service: Arc::new(TopologyService::new(
                Arc::new(db.into_connection()),
                Arc::new(policy),
                Some(Arc::new(process)),
            )),
        }))
    }

    /// No separate proxy process is reporting: the second read of a status.
    fn no_proxies() -> Vec<Vec<BTreeMap<&'static str, Value>>> {
        vec![Vec::new()]
    }

    fn no_nodes() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<BTreeMap<&'static str, Value>>::new()])
            .append_query_results(no_proxies())
    }

    async fn get_status(
        app: Router,
        auth: Option<temps_auth::AuthContext>,
    ) -> (StatusCode, String, serde_json::Value) {
        let mut request = Request::builder()
            .uri("/platform/topology")
            .body(Body::empty())
            .expect("request");
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = app.oneshot(request).await.expect("the router answers");
        let status = response.status();
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, content_type, body)
    }

    #[tokio::test]
    async fn the_topology_requires_authentication() {
        let (status, _, _) =
            get_status(app(no_nodes(), LocalWorkloadPolicy::full(true)), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_topology_needs_settings_read() {
        let (status, content_type, body) = get_status(
            app(no_nodes(), LocalWorkloadPolicy::full(true)),
            Some(outsider()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            content_type.starts_with("application/problem+json"),
            "{content_type}"
        );
    }

    #[tokio::test]
    async fn a_single_machine_reports_that_workloads_share_it_with_the_key() {
        let (status, _, body) = get_status(
            app(no_nodes(), LocalWorkloadPolicy::full(true)),
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["layout"], "single_host");
        assert_eq!(body["control_plane_workloads"], "placed_here");
        assert_eq!(body["profile"], "full");
        assert_eq!(
            body["control_plane"]["roles"],
            serde_json::json!([
                "console_api",
                "public_ingest",
                "key_material",
                "public_proxy",
                "workloads",
                "builds"
            ])
        );
        assert_eq!(body["control_plane"]["key_material"], "data_directory");
        assert_eq!(body["control_plane"]["database_address"], "local_address");
        assert_eq!(body["control_plane"]["public_proxy"], "in_process");
        assert_eq!(body["proxies"], serde_json::json!([]));
        assert_eq!(body["workers"]["total"], 0);
        assert_eq!(
            body["docs_url"],
            "https://temps.sh/docs/multi-node#trust-boundaries"
        );
        assert!(body["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("same machine")));
    }

    #[tokio::test]
    async fn a_control_plane_without_workloads_reports_the_policy_and_not_isolation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                worker_row(serde_json::json!({})),
                worker_row(serde_json::json!({ "temps.sh/role": "builder" })),
            ]])
            .append_query_results(no_proxies());
        let (status, _, body) = get_status(
            app(db, LocalWorkloadPolicy::control_plane(false)),
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["layout"], "workers_only");
        assert_eq!(
            body["control_plane_workloads"],
            "not_placed_existing_unchecked"
        );
        assert_eq!(body["profile"], "control-plane");
        assert_eq!(body["workers"]["total"], 2);
        assert_eq!(body["workers"]["applications"], 1);
        assert_eq!(body["workers"]["builders"], 1);
        assert_eq!(body["workers"]["accepting_applications"], 1);
        assert_eq!(body["workers"]["accepting_builds"], 1);
        assert!(body["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("already running there are not checked")));
        let roles = body["control_plane"]["roles"].as_array().expect("roles");
        assert!(
            !roles.contains(&serde_json::json!("workloads")),
            "{roles:?}"
        );
        assert!(!roles.contains(&serde_json::json!("builds")), "{roles:?}");
    }

    #[tokio::test]
    async fn a_failed_read_is_a_problem_that_names_it() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![DbErr::Custom("connection reset".to_string())]);
        let (status, content_type, body) = get_status(
            app(db, LocalWorkloadPolicy::full(true)),
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(
            content_type.starts_with("application/problem+json"),
            "{content_type}"
        );
        assert_eq!(body["title"], "Topology Status Unavailable");
        assert!(body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("list the nodes")));
    }
}
