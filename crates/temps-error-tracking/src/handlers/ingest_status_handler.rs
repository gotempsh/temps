// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Instance-wide state of error ingest: how much the durable spool holds,
//! whether ingest is refusing events and why, every refusal (spool, rate
//! limit, parse budget), drop and dead letter since the server started, and
//! what forwarding to other trackers did.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Utc};
use temps_authz::{
    deny_deployment_token, permission_guard, project_access_guard, project_scope_guard, RequireAuth,
};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use serde::Serialize;
use utoipa::ToSchema;

use crate::sentry::forwarding::{EnvelopeForwarder, ForwardTotals};
use crate::sentry::parse_budget::ParseBudget;
use crate::sentry::rate_limiter::{IngestRateLimiter, ProjectRateLimited};
use crate::services::ingest_spool::{ErrorSpool, SpoolStatus};

/// Error ingest since the server started: the spool's state and counters,
/// the requests refused before reaching it, and forwarding.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorIngestStatus {
    /// When the counters below began: the server's start.
    #[schema(value_type = String, format = DateTime)]
    pub started_at: DateTime<Utc>,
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

/// Why ingest is not taking events normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IngestDegradedReason {
    /// Free disk is below the floor: events are refused with 503.
    DiskLow,
    /// The backlog waiting for the database is at its cap: events are
    /// refused with 503.
    BacklogFull,
    /// The database cannot be reached. Events already accepted wait on disk
    /// and are stored once it is back, but SDK requests are refused with 503
    /// (and retried): a DSN key cannot be checked without the database.
    DatabaseUnavailable,
}

/// Error ingest as one project sees it: whether this server takes its
/// events, and how often its own rate limit refused them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProjectIngestStatus {
    /// Whether the server takes error events now. False while the disk is
    /// low, the backlog is full or the database (which checks DSN keys) is
    /// unreachable; SDKs retry what is refused.
    pub accepting: bool,
    /// Why ingest is degraded, the most severe first; `None` when it is not.
    pub reason: Option<IngestDegradedReason>,
    /// Requests of this project refused with 429 for being over its DSN's
    /// per-minute limit, since `counted_since`.
    pub rate_limited_requests: u64,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_rate_limited_at: Option<DateTime<Utc>>,
    /// When counting began: the server's start.
    #[schema(value_type = String, format = DateTime)]
    pub counted_since: DateTime<Utc>,
}

impl ProjectIngestStatus {
    /// The project's view of the server-wide spool and its own refusals.
    pub fn new(
        spool: &SpoolStatus,
        refusals: Option<ProjectRateLimited>,
        counted_since: DateTime<Utc>,
    ) -> Self {
        let backlog_full = spool.spool_max_bytes > 0 && spool.spool_bytes >= spool.spool_max_bytes;
        let reason = if spool.disk_low {
            Some(IngestDegradedReason::DiskLow)
        } else if backlog_full {
            Some(IngestDegradedReason::BacklogFull)
        } else if !spool.database_available {
            Some(IngestDegradedReason::DatabaseUnavailable)
        } else {
            None
        };
        Self {
            accepting: reason.is_none(),
            reason,
            rate_limited_requests: refusals.map_or(0, |refused| refused.refused_requests),
            last_rate_limited_at: refusals.map(|refused| refused.last_refused_at),
            counted_since,
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(get_error_ingest_status, get_project_ingest_status),
    components(schemas(
        ErrorIngestStatus,
        SpoolStatus,
        ForwardTotals,
        ProjectIngestStatus,
        IngestDegradedReason
    )),
    tags((name = "ingestion-health", description = "Approximate SDK-reported telemetry discards"))
)]
pub struct IngestStatusApiDoc;

pub struct IngestStatusState {
    pub error_spool: ErrorSpool,
    pub rate_limiter: IngestRateLimiter,
    pub parse_budget: ParseBudget,
    pub forwarder: Arc<EnvelopeForwarder>,
    /// When the counters began: the server's start.
    pub started_at: DateTime<Utc>,
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

pub fn routes() -> Router<Arc<IngestStatusState>> {
    Router::new()
        .route(
            "/error-tracking/ingest-status",
            get(get_error_ingest_status),
        )
        .route(
            "/projects/{project_id}/error-tracking/ingest-status",
            get(get_project_ingest_status),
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
        started_at: state.started_at,
        spool: state.error_spool.status(),
        rate_limited_requests: state.rate_limiter.refused_over_project_limit(),
        unknown_key_refused_requests: state.rate_limiter.refused_unknown_key_budget(),
        parse_budget_refused_requests: state.parse_budget.refused_requests(),
        parse_budget_bytes: state.parse_budget.budget_bytes() as u64,
        forwarding: state.forwarder.totals(),
    }))
}

/// Whether this server takes the project's error events, and how often its
/// rate limit refused them
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-tracking/ingest-status",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "Whether ingest accepts events, and the project's rate-limit refusals", body = ProjectIngestStatus),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Error tracking read permission or project access required")
    ),
    tag = "ingestion-health",
    security(("bearer_auth" = []))
)]
pub async fn get_project_ingest_status(
    State(state): State<Arc<IngestStatusState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
) -> Result<Json<ProjectIngestStatus>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    Ok(Json(ProjectIngestStatus::new(
        &state.error_spool.status(),
        state.rate_limiter.project_refusals(project_id).await,
        state.started_at,
    )))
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
                started_at: Utc::now(),
                project_access_checker: None,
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

    #[tokio::test]
    async fn a_project_reader_sees_whether_ingest_accepts_and_its_own_refusals() {
        let (state, _dir) = state();
        assert!(state.rate_limiter.check(5, Some(1)).await);
        assert!(!state.rate_limiter.check(5, Some(1)).await);

        let Json(status) = get_project_ingest_status(
            State(state.clone()),
            RequireAuth(test_user(3, Role::Reader)),
            Path(5),
        )
        .await
        .expect("a reader may read its project's ingest");
        assert!(status.accepting);
        assert_eq!(status.reason, None);
        assert_eq!(status.rate_limited_requests, 1);
        assert!(status.last_rate_limited_at.is_some());
        assert_eq!(status.counted_since, state.started_at);

        let Json(other) = get_project_ingest_status(
            State(state),
            RequireAuth(test_user(3, Role::Reader)),
            Path(6),
        )
        .await
        .expect("status");
        assert_eq!(other.rate_limited_requests, 0, "only its own refusals");
        assert_eq!(other.last_rate_limited_at, None);
        let json = serde_json::to_value(&other).expect("json");
        assert!(json["counted_since"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')));
    }

    #[tokio::test]
    async fn the_project_status_needs_error_read_on_that_project() {
        let (state, _dir) = state();
        let user = test_user(9, Role::Admin)
            .user
            .clone()
            .expect("a session has a user");
        let no_read = temps_authz::AuthContext::new_api_key(
            user.clone(),
            None,
            Some(vec![temps_authz::Permission::ProjectsRead]),
            "ci".to_string(),
            2,
        );
        let denied = get_project_ingest_status(State(state.clone()), RequireAuth(no_read), Path(1))
            .await
            .expect_err("error-tracking read is required");
        assert_eq!(denied.status_code, StatusCode::FORBIDDEN);
        assert!(denied.body.contains_key("title"), "{:?}", denied.body);

        let other_project = temps_authz::AuthContext::new_api_key(
            user,
            None,
            Some(vec![temps_authz::Permission::ErrorTrackingRead]),
            "ci".to_string(),
            3,
        )
        .with_api_key_scope(Some(temps_authz::ApiKeyScope {
            project_id: 2,
            environment_id: None,
        }));
        let out_of_scope =
            get_project_ingest_status(State(state), RequireAuth(other_project), Path(1))
                .await
                .expect_err("a key scoped to another project");
        assert_eq!(out_of_scope.status_code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_project_status_needs_a_token() {
        let (state, _dir) = state();
        let server = TestServer::new(routes().with_state(state));
        let response = server.get("/projects/5/error-tracking/ingest-status").await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_full_disk_or_backlog_refuses_and_an_unreachable_database_only_holds() {
        let healthy = SpoolStatus {
            database_available: true,
            spool_max_bytes: 100,
            ..SpoolStatus::default()
        };
        let since = Utc::now();
        let of = |spool: SpoolStatus| ProjectIngestStatus::new(&spool, None, since);

        let ok = of(healthy.clone());
        assert!(ok.accepting);
        assert_eq!(ok.reason, None);

        let held = of(SpoolStatus {
            database_available: false,
            ..healthy.clone()
        });
        assert!(
            !held.accepting,
            "a DSN key cannot be checked, so SDK requests are refused with 503"
        );
        assert_eq!(held.reason, Some(IngestDegradedReason::DatabaseUnavailable));

        let full = of(SpoolStatus {
            database_available: false,
            spool_bytes: 100,
            ..healthy.clone()
        });
        assert!(!full.accepting);
        assert_eq!(
            full.reason,
            Some(IngestDegradedReason::BacklogFull),
            "a full backlog outranks the database it waits for"
        );

        let disk = of(SpoolStatus {
            disk_low: true,
            spool_bytes: 100,
            ..healthy
        });
        assert!(!disk.accepting);
        assert_eq!(disk.reason, Some(IngestDegradedReason::DiskLow));
        let json = serde_json::to_value(&disk).expect("json");
        assert_eq!(json["reason"], "disk_low");
    }

    #[tokio::test]
    async fn the_counters_say_when_they_began() {
        let (state, _dir) = state();
        let started_at = state.started_at;
        let Json(status) =
            get_error_ingest_status(State(state), RequireAuth(test_user(1, Role::Admin)))
                .await
                .expect("status");
        assert_eq!(status.started_at, started_at);
        let json = serde_json::to_value(&status).expect("json");
        assert!(json["started_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')));
    }

    /// Every route of this module: 401 without a credential, 403 (Problem
    /// Details) without error-tracking permission, for a reader on a write,
    /// and for a key scoped to another project.
    #[tokio::test]
    async fn the_project_status_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{
            expect_each, no_error_tracking_key, other_project_key, Call,
        };
        use axum::http::StatusCode;
        let (state, _dir) = state();
        let router = routes().with_state(state);
        let read = || {
            vec![Call::new(
                "GET",
                "/projects/1/error-tracking/ingest-status",
                r#"{}"#,
            )]
        };
        let write = Vec::<Call>::new;
        let all = || [read(), write()].concat();
        expect_each(&router, &all(), None, StatusCode::UNAUTHORIZED).await;
        expect_each(
            &router,
            &all(),
            Some(&no_error_tracking_key()),
            StatusCode::FORBIDDEN,
        )
        .await;
        expect_each(
            &router,
            &all(),
            Some(&other_project_key(2)),
            StatusCode::FORBIDDEN,
        )
        .await;
    }

    /// The server-wide status: 401 without a credential, 403 (Problem
    /// Details) for a reader without system read, and for a key scoped to one
    /// project even when it holds system read: a scoped key reaches only its
    /// project's paths.
    #[tokio::test]
    async fn the_server_status_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{expect_each, other_project_key, reader, Call};
        use axum::http::StatusCode;
        let (state, _dir) = state();
        let router = routes().with_state(state);
        let calls = || vec![Call::new("GET", "/error-tracking/ingest-status", "{}")];
        expect_each(&router, &calls(), None, StatusCode::UNAUTHORIZED).await;
        expect_each(&router, &calls(), Some(&reader()), StatusCode::FORBIDDEN).await;
        expect_each(
            &router,
            &calls(),
            Some(&other_project_key(2)),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
}
