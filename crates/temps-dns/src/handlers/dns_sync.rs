// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Internal DNS sync endpoint — per-node Hickory resolvers poll this for
//! the records they should serve in the `*.temps.local` zone (ADR-011).
//!
//! ## Auth
//!
//! Same scheme as `temps-deployments::handlers::network`: per-node bearer
//! token presented in `Authorization: Bearer …`, sha256-hashed and compared
//! in constant time against `nodes.token_hash`. The `node_id` in the path
//! must match the token's node — a worker cannot fetch another worker's
//! state.
//!
//! ## Two endpoints
//!
//! - `GET /internal/nodes/{node_id}/dns/changes?since=N` — returns an empty
//!   response when the node is current, otherwise `full_snapshot: true` plus
//!   the entire authoritative zone. Endpoint replacement deletes old row IDs,
//!   so incremental changes are unsafe until durable deletion tombstones exist.
//! - `POST /internal/nodes/{node_id}/dns/ack` — agent reports the highest
//!   generation it has applied. Updates `node_dns_state` so ops can detect
//!   drift.
//!
//! Both endpoints are deliberately *not* under `RequireAuth` (which expects
//! user JWT). They use raw bearer-token validation against the nodes table.

use std::sync::Arc;
use temps_core::crypto::constant_time_eq;
use temps_core::crypto::sha256_hex;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use sea_orm::{DatabaseConnection, EntityTrait};
use serde::{Deserialize, Serialize};
use temps_core::problemdetails::{self, Problem};

use crate::services::deployment_publisher::{scope_internal_names, ResolverScope};
use temps_entities::{nodes, service_endpoints};
use tracing::{error, warn};
use utoipa::{IntoParams, ToSchema};

use crate::services::{DnsRegistry, DnsRegistryError};

/// Application state for the internal DNS sync endpoints.
///
/// Distinct from `DnsAppState` (the user-facing DNS provider state) because
/// the sync endpoints have a different auth model and a different consumer
/// (the per-node agent, not interactive users). Wiring up both states in
/// the plugin means the user-facing handlers stay free of `DnsRegistry`
/// noise and vice versa.
pub struct DnsSyncAppState {
    pub registry: Arc<DnsRegistry>,
    pub db: Arc<DatabaseConnection>,
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct DnsChangesQuery {
    /// Highest generation the agent has already applied. Pass `0` to
    /// request a full zone snapshot. Defaults to `0` if omitted.
    #[serde(default)]
    pub since: i64,
}

/// One DNS record on the wire. Mirrors `service_endpoints::Model` but
/// keeps the API stable across entity evolution. `target_ip` is a string
/// (v4 or v6 literal, or CNAME target hostname) parsed by the resolver.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct EndpointDto {
    pub id: i64,
    pub fqdn: String,
    pub record_type: String,
    pub target_ip: Option<String>,
    pub target_port: Option<i32>,
    pub ttl: i32,
    pub owner_kind: String,
    pub owner_id: i64,
    pub node_id: Option<i32>,
    pub generation: i64,
}

impl From<service_endpoints::Model> for EndpointDto {
    fn from(m: service_endpoints::Model) -> Self {
        Self {
            id: m.id,
            fqdn: m.fqdn,
            record_type: m.record_type,
            target_ip: m.target_ip,
            target_port: m.target_port,
            ttl: m.ttl,
            owner_kind: m.owner_kind,
            owner_id: m.owner_id,
            node_id: m.node_id,
            generation: m.generation,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DnsChangesResponse {
    /// Highest generation included in this response. Agent ACKs this back.
    pub generation: i64,
    /// `true` ⇒ replace the local zone with `records`. `false` ⇒ merge
    /// `records` into the existing zone (and remove `removed_ids`).
    pub full_snapshot: bool,
    pub records: Vec<EndpointDto>,
    /// IDs the agent should remove from its zone. Always empty in the v1
    /// protocol — the resolver reconciles by name on snapshot mode. Kept
    /// in the wire format so a future tombstone-based protocol doesn't
    /// require a breaking change.
    pub removed_ids: Vec<i64>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DnsAckRequest {
    /// Highest generation the agent has actually applied locally.
    pub applied_generation: i64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DnsAckResponse {
    pub node_id: i32,
    pub applied_generation: i64,
    pub server_generation: i64,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /internal/nodes/{node_id}/dns/changes?since=N`
#[utoipa::path(
    tag = "Internal DNS",
    get,
    path = "/internal/nodes/{node_id}/dns/changes",
    params(
        ("node_id" = i32, Path, description = "Node id, must match the bearer token's node"),
        DnsChangesQuery,
    ),
    responses(
        (status = 200, description = "Diff or full snapshot", body = DnsChangesResponse),
        (status = 401, description = "Missing or invalid bearer token"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_dns_changes(
    State(app_state): State<Arc<DnsSyncAppState>>,
    headers: HeaderMap,
    Path(node_id): Path<i32>,
    Query(q): Query<DnsChangesQuery>,
) -> Result<impl IntoResponse, Problem> {
    authenticate_node(&app_state.db, &headers, node_id).await?;

    let change_set = app_state
        .registry
        .get_changes_since(q.since)
        .await
        .map_err(Problem::from)?;

    let records = worker_view(
        &app_state.registry,
        node_id,
        change_set.records,
        temps_core::node_liveness::process_watching_since(),
    )
    .await
    .map_err(Problem::from)?;
    Ok(Json(DnsChangesResponse {
        generation: change_set.generation,
        full_snapshot: change_set.full_snapshot,
        records: records.into_iter().map(EndpointDto::from).collect(),
        removed_ids: change_set.removed_ids,
    }))
}

/// `POST /internal/nodes/{node_id}/dns/ack`
#[utoipa::path(
    tag = "Internal DNS",
    post,
    path = "/internal/nodes/{node_id}/dns/ack",
    params(
        ("node_id" = i32, Path, description = "Node id, must match the bearer token's node"),
    ),
    request_body = DnsAckRequest,
    responses(
        (status = 200, description = "ACK accepted", body = DnsAckResponse),
        (status = 400, description = "ACK higher than server generation"),
        (status = 401, description = "Missing or invalid bearer token"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn post_dns_ack(
    State(app_state): State<Arc<DnsSyncAppState>>,
    headers: HeaderMap,
    Path(node_id): Path<i32>,
    Json(body): Json<DnsAckRequest>,
) -> Result<impl IntoResponse, Problem> {
    authenticate_node(&app_state.db, &headers, node_id).await?;

    let state = app_state
        .registry
        .ack_applied(node_id, body.applied_generation)
        .await
        .map_err(Problem::from)?;

    // Read current generation back via a lightweight changes-since-current
    // call — gives the agent a hint about whether more work is pending.
    let server_generation = app_state
        .registry
        .get_changes_since(state.applied_generation)
        .await
        .map(|c| c.generation)
        .unwrap_or(state.applied_generation);

    Ok(Json(DnsAckResponse {
        node_id: state.node_id,
        applied_generation: state.applied_generation,
        server_generation,
    }))
}

// ---------------------------------------------------------------------------
// Auth helper
// ---------------------------------------------------------------------------
//
// Mirrors `temps-deployments::handlers::network::list_peers`. We deliberately
// duplicate rather than depend on `temps-deployments` (which would invert the
// crate dependency graph). The helper is small enough that the duplication
// cost is lower than the dep-graph cost.

async fn authenticate_node(
    db: &DatabaseConnection,
    headers: &HeaderMap,
    node_id: i32,
) -> Result<(), Problem> {
    let token = extract_bearer_token(headers)?;
    let node = nodes::Entity::find_by_id(node_id)
        .one(db)
        .await
        .map_err(|e| {
            error!(node_id, "node lookup failed: {}", e);
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Database Error")
                .with_detail(format!("Failed to look up node {}: {}", node_id, e))
        })?
        .ok_or_else(|| {
            problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Node Not Found")
                .with_detail(format!("Node {} does not exist", node_id))
        })?;
    let token_hash = sha256_hex(token);
    if !constant_time_eq(node.token_hash.as_bytes(), token_hash.as_bytes()) {
        warn!(node_id, "Invalid DNS sync token");
        return Err(worker_auth_problem()
            .with_title("Invalid Token")
            .with_detail(format!("Worker credential rejected for node {node_id}. Check the node ID and control-plane address in the worker join configuration; rejoin if the token was revoked.")));
    }
    Ok(())
}

/// The records worker `node_id`'s resolver is sent (ADR-104 D6): each
/// environment's name answered with that node's own internal proxy, and a
/// worker that stopped sending heartbeats (counted from `watching_since`) left
/// out of the names' fallback. Done here, not in the agent, so an agent that
/// predates it gets the right answer too.
///
/// When the silent workers cannot be read, the request fails rather than
/// answering without them: the resolver would apply that view and acknowledge
/// its generation, and nothing would send it again until the zone next
/// changed. Failing keeps the resolver on its last view, and it asks again.
/// Nothing is read when there are no records to scope.
async fn worker_view(
    registry: &DnsRegistry,
    node_id: i32,
    records: Vec<service_endpoints::Model>,
    watching_since: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<service_endpoints::Model>, DnsRegistryError> {
    if records.is_empty() {
        return Ok(records);
    }
    let silent = registry
        .silent_worker_ids(watching_since)
        .await
        .map_err(|error| {
            warn!(
                node_id,
                %error,
                "could not read which workers stopped sending heartbeats; refusing this DNS sync so the worker retries"
            );
            error
        })?;
    Ok(scope_internal_names(
        records,
        ResolverScope::Worker(node_id),
        &silent,
    ))
}

fn worker_auth_problem() -> Problem {
    problemdetails::new(StatusCode::UNAUTHORIZED)
        .with_value("code", "WORKER_CREDENTIAL_REQUIRED")
        .with_value("remedy", "Use this node's operator-issued bearer token. Check that the worker's node ID and control-plane address match its join configuration; rejoin the worker if its credential was revoked. Console sign-in does not authorize this endpoint.")
}

fn extract_bearer_token(headers: &HeaderMap) -> Result<&str, Problem> {
    let auth_header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            worker_auth_problem()
                .with_title("Missing Authorization")
                .with_detail("Bearer token required for node authentication")
        })?;
    let token = auth_header.strip_prefix("Bearer ").ok_or_else(|| {
        worker_auth_problem()
            .with_title("Invalid Authorization")
            .with_detail("Authorization header must use Bearer scheme")
    })?;
    if token.is_empty() || token.len() > 256 {
        return Err(worker_auth_problem()
            .with_title("Invalid Authorization")
            .with_detail("Bearer token length is invalid"));
    }
    Ok(token)
}

// ---------------------------------------------------------------------------
// DnsRegistryError -> Problem
// ---------------------------------------------------------------------------

impl From<DnsRegistryError> for Problem {
    fn from(error: DnsRegistryError) -> Self {
        match error {
            DnsRegistryError::NotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("DNS Endpoint Not Found")
                .with_detail(error.to_string()),
            DnsRegistryError::NodeStateNotFound { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Node DNS State Not Found")
                    .with_detail(error.to_string())
            }
            DnsRegistryError::Validation { .. } | DnsRegistryError::InvalidIp { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Validation Error")
                    .with_detail(error.to_string())
            }
            DnsRegistryError::NameClaimed { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("DNS Name Held By Another Owner")
                .with_detail(error.to_string()),
            DnsRegistryError::AckTooHigh { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("ACK Generation Out Of Range")
                .with_detail(error.to_string()),
            DnsRegistryError::TooManyNamedAddresses { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Too Many Named Addresses")
                    .with_detail(error.to_string())
            }
            DnsRegistryError::Database(_) => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail(error.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests (handler-local — service-layer behaviour is tested in the registry).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn endpoint(node_id: i32, ip: &str) -> temps_entities::service_endpoints::Model {
        temps_entities::service_endpoints::Model {
            id: i64::from(node_id),
            fqdn: "production.shop.temps.local".into(),
            record_type: "A".into(),
            target_ip: Some(ip.into()),
            target_port: Some(80),
            ttl: 10,
            owner_kind: "environment".into(),
            owner_id: 7,
            node_id: Some(node_id),
            generation: 1,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// F-dns-3: a sync whose silent workers cannot be read fails, so the
    /// worker keeps its last view and asks again, instead of applying and
    /// acknowledging a view that hands out a lost worker's address.
    #[tokio::test]
    async fn a_sync_fails_when_the_silent_workers_cannot_be_read() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let registry = DnsRegistry::new(Arc::new(db));
        let watching_since = chrono::Utc::now() - chrono::Duration::hours(1);
        let result = worker_view(
            &registry,
            9,
            vec![endpoint(3, "10.205.0.1"), endpoint(4, "10.206.0.1")],
            watching_since,
        )
        .await;
        assert!(result.is_err(), "{result:?}");
    }

    /// An idle poll has nothing to scope and reads nothing.
    #[tokio::test]
    async fn an_empty_sync_reads_no_silent_workers() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        // No result queued: any query would fail.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let registry = DnsRegistry::new(Arc::new(db));
        let view = worker_view(
            &registry,
            9,
            Vec::new(),
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .await
        .expect("nothing to read");
        assert!(view.is_empty());
    }

    #[test]
    fn extract_bearer_token_happy() {
        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("Bearer abc123"));
        assert_eq!(extract_bearer_token(&h).unwrap(), "abc123");
    }

    #[test]
    fn extract_bearer_token_missing() {
        let h = HeaderMap::new();
        assert!(extract_bearer_token(&h).is_err());
    }

    #[test]
    fn extract_bearer_token_wrong_scheme() {
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            HeaderValue::from_static("Basic Zm9vOmJhcg=="),
        );
        assert!(extract_bearer_token(&h).is_err());
    }
    #[test]
    fn worker_auth_failure_has_worker_remediation() {
        let problem = extract_bearer_token(&HeaderMap::new()).unwrap_err();
        assert_eq!(problem.status_code, StatusCode::UNAUTHORIZED);
        assert_eq!(problem.body["code"], "WORKER_CREDENTIAL_REQUIRED");
        assert!(problem.body["remedy"].as_str().unwrap().contains("rejoin"));
    }
}
