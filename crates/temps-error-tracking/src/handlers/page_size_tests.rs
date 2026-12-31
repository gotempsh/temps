// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The release, client-outcome and feedback lists take `page_size=0` as the
//! smallest page instead of a validation error or a paginator panic.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
use temps_authz::{AuthContext, RequireAuth, Role};

use super::client_outcome_handler::{list_client_outcomes, ClientOutcomeQuery};
use super::feedback_handler::{list_project_feedback, FeedbackQuery};
use super::group_workflow_handler::tests::RecordingAuditLogger;
use super::release_handler::{list_telemetry_releases, ReleaseQuery, ReleaseState};
use super::types::AppState;
use crate::services::{ErrorAlertService, ErrorTrackingService};

fn admin() -> RequireAuth {
    let now = chrono::Utc::now();
    let user = temps_entities::users::Model {
        id: 1,
        name: "Test".into(),
        email: "test@example.com".into(),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    };
    RequireAuth(AuthContext::new_session(user, Role::Admin))
}

fn state(db: MockDatabase) -> State<Arc<AppState>> {
    let db = Arc::new(db.into_connection());
    State(Arc::new(AppState {
        error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
        alert_service: Arc::new(ErrorAlertService::new(db)),
        audit_service: Arc::new(RecordingAuditLogger::default()),
        project_access_checker: None,
    }))
}

/// A windowed list: the `SET LOCAL` statement, then one row of items + total.
fn windowed(total_column: &str) -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        }])
        .append_query_results([vec![BTreeMap::from([
            (
                "items".to_string(),
                Value::Json(Some(Box::new(serde_json::json!([])))),
            ),
            (total_column.to_string(), Value::BigInt(Some(0))),
        ])]])
}

#[tokio::test]
async fn the_release_list_accepts_a_zero_page_size() {
    let db = Arc::new(windowed("total").into_connection());
    let telemetry = crate::services::release_service::telemetry_over(
        db.clone(),
        Arc::new(temps_otel::test_support::MockOtelStorage::new()),
    );
    let response = list_telemetry_releases(
        State(Arc::new(ReleaseState {
            releases: Arc::new(crate::services::release_service::ReleaseService::new(
                db, telemetry,
            )),
            project_access_checker: None,
        })),
        admin(),
        Path(1),
        Query(ReleaseQuery {
            release: None,
            days: None,
            page: None,
            page_size: Some(0),
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn the_client_outcome_list_accepts_zero_and_oversized_page_sizes() {
    for requested in [0u64, 101] {
        let response = list_client_outcomes(
            state(windowed("total")),
            admin(),
            Path(1),
            Query(ClientOutcomeQuery {
                days: None,
                page: None,
                page_size: Some(requested),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), 200, "requested {requested}");
    }
}

#[tokio::test]
async fn the_feedback_list_accepts_zero_and_oversized_page_sizes() {
    for requested in [0u64, 101] {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "total".to_string(),
                Value::BigInt(Some(0)),
            )])]])
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()]);
        let response = list_project_feedback(
            state(db),
            admin(),
            Path(1),
            Query(FeedbackQuery {
                status: None,
                page: None,
                page_size: Some(requested),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), 200, "requested {requested}");
    }
}
