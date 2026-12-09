// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Open an error event by the ID an SDK returned for it (shown on crash
//! dialogs and in application logs).

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    routing::get,
    Json, Router,
};
use serde::Serialize;
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::{OpenApi, ToSchema};

use super::handler::{ErrorEventResponse, ErrorGroupResponse};
use super::types::AppState;

#[derive(OpenApi)]
#[openapi(
    paths(get_error_event_by_sdk_id),
    components(schemas(SdkEventLookupResponse)),
    tags((name = "error-tracking", description = "Error tracking event lookup"))
)]
pub struct EventLookupApiDoc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/projects/{project_id}/errors/events/by-sentry-id/{event_id}",
        get(get_error_event_by_sdk_id),
    )
}

/// The event an SDK reported with an event ID, and its issue.
#[derive(Debug, Serialize, ToSchema)]
pub struct SdkEventLookupResponse {
    pub event: ErrorEventResponse,
    pub group: ErrorGroupResponse,
}

/// Find an error event by the event ID the SDK returned for it
#[utoipa::path(
    get,
    path = "/projects/{project_id}/errors/events/by-sentry-id/{event_id}",
    tag = "error-tracking",
    operation_id = "getErrorEventBySdkId",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("event_id" = String, Path, description = "Event ID the SDK returned: 32 hexadecimal digits, with or without dashes")
    ),
    responses(
        (status = 200, description = "The newest stored event with this ID, and its issue", body = SdkEventLookupResponse),
        (status = 400, description = "Not an event ID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No stored event of this project has the ID; the Problem carries `event_id`"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_error_event_by_sdk_id(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, event_id)): Path<(i32, String)>,
) -> Result<Json<SdkEventLookupResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let (event, group) = state
        .error_tracking_service
        .find_event_by_sdk_id(project_id, &event_id)
        .await?;
    Ok(Json(SdkEventLookupResponse {
        event: ErrorEventResponse::from(event),
        group: ErrorGroupResponse::from(group),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::group_workflow_handler::tests::{
        app_state, test_user, RecordingAuditLogger,
    };
    use crate::services::types::CreateErrorEventData;
    use axum::http::StatusCode;
    use temps_authz::Role;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    const EVENT_ID: &str = "4f2a9c1e7b3d4e8f9a0b1c2d3e4f5a6b";

    fn event(project_id: i32, sdk_event_id: &str) -> CreateErrorEventData {
        CreateErrorEventData {
            source: Some("sentry".to_string()),
            exception_type: Some("TypeError".to_string()),
            exception_value: Some("cart total is undefined".to_string()),
            raw_sentry_event: Some(serde_json::json!({ "event_id": sdk_event_id })),
            project_id,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn without_a_token_the_lookup_is_401() {
        use tower::ServiceExt;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = app_state(&db, Arc::new(RecordingAuditLogger::default()));
        let response = routes()
            .with_state(state)
            .oneshot(
                axum::http::Request::get(format!(
                    "/projects/1/errors/events/by-sentry-id/{EVENT_ID}"
                ))
                .body(axum::body::Body::empty())
                .expect("request"),
            )
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn without_error_tracking_read_or_outside_the_key_scope_it_is_403() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = app_state(&db, Arc::new(RecordingAuditLogger::default()));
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
        let denied = get_error_event_by_sdk_id(
            State(state.clone()),
            RequireAuth(no_read),
            Path((1, EVENT_ID.to_string())),
        )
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
        let out_of_scope = get_error_event_by_sdk_id(
            State(state),
            RequireAuth(other_project),
            Path((1, EVENT_ID.to_string())),
        )
        .await
        .expect_err("a key scoped to another project");
        assert_eq!(out_of_scope.status_code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn an_event_is_found_by_its_sdk_id_and_a_missing_one_names_the_id() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping event lookup handler test: {error}");
                return;
            }
            Err(error) => panic!("event lookup handler test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project_id = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let other_project =
            crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let state = app_state(&db, Arc::new(RecordingAuditLogger::default()));
        let group_id = state
            .error_tracking_service
            .process_error_event(event(project_id, EVENT_ID))
            .await
            .expect("ingest");
        state
            .error_tracking_service
            .process_error_event(event(other_project, "0123456789abcdef0123456789abcdef"))
            .await
            .expect("ingest elsewhere");
        let lookup = |project: i32, id: &str| {
            get_error_event_by_sdk_id(
                State(state.clone()),
                RequireAuth(test_user(9, Role::Reader)),
                Path((project, id.to_string())),
            )
        };

        let found = lookup(project_id, EVENT_ID).await.expect("found").0;
        assert_eq!(found.group.id, group_id);
        assert_eq!(found.event.error_group_id, group_id);
        // The dashed, upper-case UUID form names the same event.
        let dashed = "4F2A9C1E-7B3D-4E8F-9A0B-1C2D3E4F5A6B";
        assert_eq!(
            lookup(project_id, dashed).await.expect("found").0.event.id,
            found.event.id
        );

        let missing = lookup(project_id, "0123456789abcdef0123456789abcdef")
            .await
            .expect_err("another project's event is not found here");
        assert_eq!(missing.status_code, StatusCode::NOT_FOUND);
        assert_eq!(
            missing.body.get("event_id").and_then(|v| v.as_str()),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            missing.body.get("project_id").and_then(|v| v.as_i64()),
            Some(i64::from(project_id))
        );

        let invalid = lookup(project_id, "not-an-id").await.expect_err("invalid");
        assert_eq!(invalid.status_code, StatusCode::BAD_REQUEST);
    }

    /// The lookup reads only the window the identity index covers: an event
    /// of last week is found, one older than the window is not, and the
    /// answer says how far back it searched.
    #[tokio::test]
    async fn the_lookup_searches_the_indexed_window_and_says_so() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping event lookup window test: {error}");
                return;
            }
            Err(error) => panic!("event lookup window test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project_id = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let state = app_state(&db, Arc::new(RecordingAuditLogger::default()));
        let received = |id: &str, days_ago: i64| CreateErrorEventData {
            received_at: Some(chrono::Utc::now() - chrono::Duration::days(days_ago)),
            ..event(project_id, id)
        };
        const RECENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1";
        const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2";
        state
            .error_tracking_service
            .process_error_event(received(RECENT, 6))
            .await
            .expect("ingest an event of six days ago");
        // Stored at the edge of the window, which has passed by the lookup.
        state
            .error_tracking_service
            .process_error_event(received(OLD, 30))
            .await
            .expect("ingest an event at the oldest receive time");
        let lookup = |id: &str| {
            get_error_event_by_sdk_id(
                State(state.clone()),
                RequireAuth(test_user(9, Role::Reader)),
                Path((project_id, id.to_string())),
            )
        };

        let recent = lookup(RECENT)
            .await
            .expect("an event of last week is found")
            .0;
        assert_eq!(
            recent
                .event
                .data
                .as_ref()
                .and_then(|d| d.pointer("/sentry/event_id")),
            Some(&serde_json::json!(RECENT))
        );
        let old = lookup(OLD)
            .await
            .expect_err("an event older than the window is not read");
        assert_eq!(old.status_code, StatusCode::NOT_FOUND);
        assert_eq!(
            old.body.get("searched_days").and_then(|v| v.as_i64()),
            Some(i64::from(
                crate::services::error_crud_service::SDK_EVENT_LOOKUP_DAYS
            ))
        );
        let detail = old
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(detail.contains("in the last 7 days"), "{detail}");
    }

    /// Every route of this module: 401 without a credential, 403 (Problem
    /// Details) without error-tracking permission, for a reader on a write,
    /// and for a key scoped to another project.
    #[tokio::test]
    async fn every_route_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{
            expect_each, no_error_tracking_key, other_project_key, Call,
        };
        use axum::http::StatusCode;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = crate::handlers::group_workflow_handler::tests::app_state(
            &db,
            Arc::new(
                crate::handlers::group_workflow_handler::tests::RecordingAuditLogger::default(),
            ),
        );
        let router = routes().with_state(state);
        let read = || {
            vec![Call::new(
                "GET",
                "/projects/1/errors/events/by-sentry-id/0123456789abcdef0123456789abcdef",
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
}
