// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Instance-wide state of the durable error ingest spool: how much is
//! waiting, whether ingest is refusing events and why, and every refusal,
//! drop and dead letter since the server started.

use std::sync::Arc;

use axum::{extract::State, routing::get, Json, Router};
use temps_authz::{deny_deployment_token, permission_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use crate::services::ingest_spool::{ErrorSpool, SpoolStatus};

#[derive(OpenApi)]
#[openapi(
    paths(get_error_ingest_status),
    components(schemas(SpoolStatus)),
    tags((name = "ingestion-health", description = "Approximate SDK-reported telemetry discards"))
)]
pub struct IngestStatusApiDoc;

pub struct IngestStatusState {
    pub error_spool: ErrorSpool,
}

pub fn routes() -> Router<Arc<IngestStatusState>> {
    Router::new().route(
        "/error-tracking/ingest-status",
        get(get_error_ingest_status),
    )
}

/// State and counters of the error ingest spool since the server started
#[utoipa::path(
    get,
    path = "/error-tracking/ingest-status",
    responses(
        (status = 200, description = "Spool state and counters", body = SpoolStatus),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "System read permission required")
    ),
    tag = "ingestion-health",
    security(("bearer_auth" = []))
)]
pub async fn get_error_ingest_status(
    State(state): State<Arc<IngestStatusState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<SpoolStatus>, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, SystemRead);
    Ok(Json(state.error_spool.status()))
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
        (Arc::new(IngestStatusState { error_spool }), dir)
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
        assert!(status.database_available);
        assert_eq!(status.accepted_events, 0);
        assert_eq!(
            status.spool_max_bytes,
            temps_config::ErrorIngestSettings::default().spool_max_bytes
        );
    }
}
