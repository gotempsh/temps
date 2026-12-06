// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /internal/nodes/{node_id}/postgres/primary-endpoints`: where each
//! PostgreSQL HA cluster's stable primary endpoint on a worker forwards to
//! ([`temps_network::primary_endpoint`]).
//!
//! Node-authenticated (the node's bearer token, as on the heartbeat). The
//! answer is the workers' view of the control plane's in-memory table, which
//! the role reconcilers keep current: no database read beyond the token
//! and policy-mode checks. A worker calls it only while its forwarder
//! listens, saying whether every cluster's port is bound, so each call also
//! records whether it serves the endpoints: apps get the endpoint in their
//! variables only while every worker does
//! ([`PrimaryEndpointTable::served_everywhere`]). A worker that enforces
//! network policy gets no endpoints, since a connection forwarded from its
//! host would bypass the policy of the app that opened it. Not audited: it
//! changes nothing but that in-memory mark. It carries member addresses and
//! ports, never credentials.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_core::crypto::{constant_time_eq, sha256_hex};
use temps_core::problemdetails::{self, Problem};
use temps_network::primary_endpoint::{
    PrimaryEndpoint, PrimaryEndpointTable, Upstream, WorkerEndpoints,
};
use tracing::warn;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::handlers::nodes::extract_bearer_token;
use crate::services::NodeService;

pub struct PrimaryEndpointsAppState {
    pub node_service: Arc<NodeService>,
    pub table: Arc<PrimaryEndpointTable>,
}

/// Where one cluster's connections go from a worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PrimaryUpstreamResponse {
    /// The primary member's container name.
    pub member: String,
    /// The address a worker dials: the member's node address.
    pub host: String,
    /// The member's published port.
    pub port: u16,
}

/// One cluster's stable primary endpoint as a worker serves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PrimaryEndpointResponse {
    pub service_id: i32,
    /// The fixed port the endpoint listens on, on every node.
    pub listen_port: u16,
    /// `null` while the cluster has no writable primary.
    pub upstream: Option<PrimaryUpstreamResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PrimaryEndpointsResponse {
    /// `false` until the control plane has started every cluster's
    /// reconciler since it started: the worker changes nothing meanwhile.
    pub loaded: bool,
    pub endpoints: Vec<PrimaryEndpointResponse>,
    /// Clusters whose primary is not known yet: the worker keeps the
    /// endpoint it has for each.
    pub pending: Vec<i32>,
}

impl From<WorkerEndpoints> for PrimaryEndpointsResponse {
    fn from(view: WorkerEndpoints) -> Self {
        Self {
            loaded: view.loaded,
            endpoints: view.endpoints.into_iter().map(Into::into).collect(),
            pending: view.pending,
        }
    }
}

impl From<Upstream> for PrimaryUpstreamResponse {
    fn from(upstream: Upstream) -> Self {
        Self {
            member: upstream.member,
            host: upstream.host,
            port: upstream.port,
        }
    }
}

impl From<PrimaryEndpoint> for PrimaryEndpointResponse {
    fn from(endpoint: PrimaryEndpoint) -> Self {
        Self {
            service_id: endpoint.service_id,
            listen_port: endpoint.listen_port,
            upstream: endpoint.upstream.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, IntoParams)]
pub struct PrimaryEndpointsQuery {
    /// Whether the worker listens on every endpoint it was given. A worker
    /// that does not say so is not counted as serving them.
    pub all_listening: Option<bool>,
}

pub fn configure_routes() -> Router<Arc<PrimaryEndpointsAppState>> {
    Router::new().route(
        "/internal/nodes/{node_id}/postgres/primary-endpoints",
        get(list_primary_endpoints),
    )
}

/// Where this worker's PostgreSQL HA primary endpoints forward to
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/internal/nodes/{node_id}/postgres/primary-endpoints",
    params(("node_id" = i32, Path, description = "Node ID"), PrimaryEndpointsQuery),
    responses(
        (status = 200, description = "Every cluster's endpoint port and current primary", body = PrimaryEndpointsResponse),
        (status = 401, description = "Missing or invalid node token"),
        (status = 404, description = "Node not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_primary_endpoints(
    State(state): State<Arc<PrimaryEndpointsAppState>>,
    Path(node_id): Path<i32>,
    Query(query): Query<PrimaryEndpointsQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Problem> {
    let token = extract_bearer_token(&headers)?;
    let node = state
        .node_service
        .get_by_id(node_id)
        .await
        .map_err(Problem::from)?;
    if !constant_time_eq(node.token_hash.as_bytes(), sha256_hex(&token).as_bytes()) {
        warn!(node_id, "Invalid node token on the primary endpoints route");
        return Err(problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Invalid Token")
            .with_detail(format!("Invalid authentication token for node {node_id}")));
    }
    let enforced = state
        .node_service
        .enforces_network_policy(node_id)
        .await
        .map_err(Problem::from)?;
    if enforced {
        state.table.worker_stops_serving(node_id);
        return Ok(Json(PrimaryEndpointsResponse {
            loaded: true,
            endpoints: Vec::new(),
            pending: Vec::new(),
        }));
    }
    if query.all_listening == Some(true) {
        state.table.worker_serves(node_id);
    } else {
        state.table.worker_stops_serving(node_id);
    }
    Ok(Json(PrimaryEndpointsResponse::from(state.table.workers())))
}

#[derive(OpenApi)]
#[openapi(
    paths(list_primary_endpoints),
    components(schemas(
        PrimaryEndpointsResponse,
        PrimaryEndpointResponse,
        PrimaryUpstreamResponse
    ))
)]
pub struct PrimaryEndpointsApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::wireguard_mesh::admin_test_support::{mock_db, node};
    use axum::body::Body;
    use axum::http::Request;
    use temps_network::primary_endpoint::ClusterPrimary;
    use tower::ServiceExt;

    const TOKEN: &str = "node-3-token";

    fn upstream(host: &str) -> Upstream {
        Upstream {
            member: "postgres-orders-node-2".to_string(),
            host: host.to_string(),
            port: 6042,
        }
    }

    fn mode(node_id: i32, mode: &str) -> temps_entities::node_network_policy_modes::Model {
        temps_entities::node_network_policy_modes::Model {
            id: node_id,
            name: format!("worker-{node_id}"),
            role: "worker".to_string(),
            status: "active".to_string(),
            network_policy_mode: mode.to_string(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn app(nodes: Vec<Vec<temps_entities::nodes::Model>>) -> Router {
        app_with(nodes, "off", Arc::new(PrimaryEndpointTable::new()))
    }

    fn app_with(
        nodes: Vec<Vec<temps_entities::nodes::Model>>,
        policy_mode: &str,
        table: Arc<PrimaryEndpointTable>,
    ) -> Router {
        let db = Arc::new(
            mock_db()
                .append_query_results(nodes)
                .append_query_results([vec![mode(3, policy_mode)]])
                .into_connection(),
        );
        table.mark_loaded();
        table.set(
            7,
            ClusterPrimary {
                listen_port: 6040,
                control_plane: Some(upstream("127.0.0.1")),
                workers: Some(upstream("10.0.0.2")),
            },
        );
        configure_routes().with_state(Arc::new(PrimaryEndpointsAppState {
            node_service: Arc::new(NodeService::new(db)),
            table,
        }))
    }

    async fn get(app: Router, node_id: i32, token: Option<&str>) -> (StatusCode, Vec<u8>) {
        get_query(app, node_id, token, "?all_listening=true").await
    }

    async fn get_query(
        app: Router,
        node_id: i32,
        token: Option<&str>,
        query: &str,
    ) -> (StatusCode, Vec<u8>) {
        let mut request = Request::get(format!(
            "/internal/nodes/{node_id}/postgres/primary-endpoints{query}"
        ));
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, body)
    }

    #[tokio::test]
    async fn a_worker_gets_the_workers_view_in_the_agents_wire_form() {
        let (status, body) = get(app(vec![vec![node(3, "worker-3", TOKEN)]]), 3, Some(TOKEN)).await;
        assert_eq!(status, StatusCode::OK);
        // The agent reads it as `temps_network`'s own type.
        let wire: WorkerEndpoints = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            wire,
            WorkerEndpoints {
                loaded: true,
                endpoints: vec![PrimaryEndpoint {
                    service_id: 7,
                    listen_port: 6040,
                    upstream: Some(upstream("10.0.0.2")),
                }],
                pending: Vec::new(),
            },
            "the worker dials the member's node address, never the control plane's loopback"
        );
    }

    #[tokio::test]
    async fn a_read_marks_the_worker_as_serving_the_endpoints() {
        let table = Arc::new(PrimaryEndpointTable::new());
        assert!(!table.served_everywhere(&[3]));
        let (status, _) = get(
            app_with(vec![vec![node(3, "worker-3", TOKEN)]], "off", table.clone()),
            3,
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(table.served_everywhere(&[3]));
        assert!(!table.served_everywhere(&[3, 4]));
    }

    /// A port another process holds leaves a cluster unserved on the
    /// worker: apps must not be given the endpoint until it listens.
    #[tokio::test]
    async fn a_worker_that_does_not_listen_on_every_port_stops_counting_as_serving() {
        let table = Arc::new(PrimaryEndpointTable::new());
        table.worker_serves(3);
        let (status, _) = get_query(
            app_with(vec![vec![node(3, "worker-3", TOKEN)]], "off", table.clone()),
            3,
            Some(TOKEN),
            "?all_listening=false",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!table.served_everywhere(&[3]));
    }

    /// A connection the worker's forwarder opens from its host would bypass
    /// the network policy of the app that opened it: a worker enforcing
    /// policy serves no endpoints, and apps keep the members' addresses.
    #[tokio::test]
    async fn a_worker_enforcing_network_policy_gets_no_endpoints() {
        let table = Arc::new(PrimaryEndpointTable::new());
        table.worker_serves(3);
        let (status, body) = get(
            app_with(
                vec![vec![node(3, "worker-3", TOKEN)]],
                "enforce",
                table.clone(),
            ),
            3,
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let wire: WorkerEndpoints = serde_json::from_slice(&body).unwrap();
        assert!(wire.loaded);
        assert!(wire.endpoints.is_empty(), "{wire:?}");
        assert!(!table.served_everywhere(&[3]));
    }

    #[tokio::test]
    async fn a_rejected_read_marks_nothing() {
        let table = Arc::new(PrimaryEndpointTable::new());
        let (status, _) = get(
            app_with(vec![vec![node(3, "worker-3", TOKEN)]], "off", table.clone()),
            3,
            Some("node-4-token"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!table.served_everywhere(&[3]));
    }

    #[tokio::test]
    async fn a_request_without_a_node_token_is_unauthorized() {
        let (status, _) = get(app(Vec::new()), 3, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn another_nodes_token_is_unauthorized() {
        let (status, body) = get(
            app(vec![vec![node(3, "worker-3", TOKEN)]]),
            3,
            Some("node-4-token"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["title"], "Invalid Token");
        assert!(problem["detail"].as_str().unwrap().contains("node 3"));
    }

    #[tokio::test]
    async fn an_unknown_node_is_not_found() {
        let (status, _) = get(app(vec![Vec::new()]), 42, Some(TOKEN)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
