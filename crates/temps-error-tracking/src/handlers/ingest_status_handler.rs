// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Instance-wide state of error ingest: how much the durable spool holds,
//! whether ingest is refusing events and why, every refusal (spool, rate
//! limit, parse budget), drop and dead letter since the server started, and
//! what forwarding to other trackers did.

use std::sync::Arc;

use axum::{extract::State, routing::get, Json, Router};
use temps_authz::{deny_deployment_token, permission_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use serde::Serialize;
use utoipa::ToSchema;

use crate::sentry::forwarding::{EnvelopeForwarder, ForwardTotals};
use crate::sentry::parse_budget::ParseBudget;
use crate::sentry::rate_limiter::IngestRateLimiter;
use crate::services::ingest_spool::{ErrorSpool, SpoolStatus};

/// Error ingest since the server started: the spool's state and counters,
/// the requests refused before reaching it, and forwarding.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorIngestStatus {
    #[serde(flatten)]
    pub spool: SpoolStatus,
    /// Requests answered 429 for being over their DSN's per-minute limit.
    pub rate_limited_requests: u64,
    /// Requests answered 429 because too many unknown DSN keys were tried
    /// in the last minute.
    pub unknown_key_refused_requests: u64,
    /// Requests answered 503 because the memory for parsing request bodies
    /// was spent by requests already being parsed. The SDK retries them.
    pub parse_budget_refused_requests: u64,
    /// Bytes requests being parsed may hold together.
    pub parse_budget_bytes: u64,
    pub forwarding: ForwardTotals,
}

#[derive(OpenApi)]
#[openapi(
    paths(get_error_ingest_status),
    components(schemas(ErrorIngestStatus, SpoolStatus, ForwardTotals)),
    tags((name = "ingestion-health", description = "Approximate SDK-reported telemetry discards"))
)]
pub struct IngestStatusApiDoc;

pub struct IngestStatusState {
    pub error_spool: ErrorSpool,
    pub rate_limiter: IngestRateLimiter,
    pub parse_budget: ParseBudget,
    pub forwarder: Arc<EnvelopeForwarder>,
}

pub fn routes() -> Router<Arc<IngestStatusState>> {
    Router::new().route(
        "/error-tracking/ingest-status",
        get(get_error_ingest_status),
    )
}

/// State and counters of error ingest since the server started
#[utoipa::path(
    get,
    path = "/error-tracking/ingest-status",
    responses(
        (status = 200, description = "Spool state, refusals and forwarding counters", body = ErrorIngestStatus),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "System read permission required")
    ),
    tag = "ingestion-health",
    security(("bearer_auth" = []))
)]
pub async fn get_error_ingest_status(
    State(state): State<Arc<IngestStatusState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<ErrorIngestStatus>, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, SystemRead);
    Ok(Json(ErrorIngestStatus {
        spool: state.error_spool.status(),
        rate_limited_requests: state.rate_limiter.refused_over_project_limit(),
        unknown_key_refused_requests: state.rate_limiter.refused_unknown_key_budget(),
        parse_budget_refused_requests: state.parse_budget.refused_requests(),
        parse_budget_bytes: state.parse_budget.budget_bytes() as u64,
        forwarding: state.forwarder.totals(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::group_workflow_handler::tests::test_user;
    use axum::http::StatusCode;
    use axum_test::TestServer;
    use temps_authz::Role;

    fn state() -> (Arc<IngestStatusState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (error_spool, _digester) = ErrorSpool::open(
            dir.path(),
            crate::services::ingest_spool::SpoolLimits::default(),
        )
        .unwrap();
        let (forwarder, _rx, _inflight) = EnvelopeForwarder::new();
        (
            Arc::new(IngestStatusState {
                error_spool,
                rate_limiter: IngestRateLimiter::new(),
                parse_budget: ParseBudget::new(64 * 1024),
                forwarder: Arc::new(forwarder),
            }),
            dir,
        )
    }

    #[tokio::test]
    async fn without_a_token_the_status_is_401() {
        let (state, _dir) = state();
        let server = TestServer::new(routes().with_state(state));
        let response = server.get("/error-tracking/ingest-status").await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_reader_without_system_read_is_refused_with_problem_details() {
        let (state, _dir) = state();
        let problem =
            get_error_ingest_status(State(state), RequireAuth(test_user(3, Role::Reader)))
                .await
                .expect_err("refused");
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert!(problem.body.contains_key("title"), "{:?}", problem.body);
    }

    #[tokio::test]
    async fn an_admin_reads_the_counters() {
        let (state, _dir) = state();
        let Json(status) =
            get_error_ingest_status(State(state), RequireAuth(test_user(1, Role::Admin)))
                .await
                .expect("status");
        assert!(status.spool.database_available);
        assert_eq!(status.spool.accepted_events, 0);
        assert_eq!(
            status.spool.spool_max_bytes,
            temps_config::ErrorIngestSettings::default().spool_max_bytes
        );
        assert_eq!(status.parse_budget_refused_requests, 0);
        assert_eq!(
            status.forwarding,
            ForwardTotals {
                budget_bytes: status.forwarding.budget_bytes,
                ..ForwardTotals::default()
            }
        );
    }

    /// Parse-budget 503s and rate-limit 429s are counted where they are
    /// decided and reported here, next to the spool's own refusals, which
    /// stay at the top level of the response.
    #[tokio::test]
    async fn refusals_before_the_spool_are_counted_and_shown() {
        let (state, _dir) = state();
        // Fill the budget; the request that no longer fits is refused once.
        let mut held = Vec::new();
        while let Ok(permit) = state.parse_budget.try_admit(0) {
            held.push(permit);
        }
        assert_eq!(held.len(), 4);
        assert!(state.rate_limiter.check(5, Some(1)).await);
        assert!(!state.rate_limiter.check(5, Some(1)).await);
        state.forwarder.offer(
            9,
            Arc::from("ciphertext"),
            axum::body::Bytes::from_static(b"x"),
        );
        drop(held);

        let Json(status) =
            get_error_ingest_status(State(state), RequireAuth(test_user(1, Role::Admin)))
                .await
                .expect("status");
        assert_eq!(status.parse_budget_refused_requests, 1);
        assert_eq!(status.parse_budget_bytes, 64 * 1024);
        assert_eq!(status.rate_limited_requests, 1);
        assert_eq!(status.unknown_key_refused_requests, 0);
        // The fixture keeps no forwarding worker, so the envelope offered
        // above could not be queued and is counted as dropped.
        assert_eq!(status.forwarding.dsns, 1);
        assert_eq!(status.forwarding.dropped, 1);
        assert_eq!(status.forwarding.inflight_bytes, 0);

        let json = serde_json::to_value(&status).expect("json");
        assert_eq!(json["rejected_spool_full"], 0, "spool fields stay flat");
        assert_eq!(json["parse_budget_refused_requests"], 1);
        assert_eq!(json["forwarding"]["dsns"], 1);
    }
}
