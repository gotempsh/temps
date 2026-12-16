// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The person API (ADR-126 D3): search, profile, timeline, unlink and
//! deletion.
//!
//! A person is resolved when asked: every visitor carrying the same
//! `user_id` is one person, nothing is rewritten, and a wrong `identify` is
//! undone by unlinking the visitor.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use temps_authz::{
    deny_deployment_token, project_permission_guard, project_scope_guard, AuthContext, RequireAuth,
};
use temps_core::problemdetails::Problem;
use temps_core::RequestMetadata;
use tracing::error;
use utoipa::OpenApi;

use super::audit::{PersonDeletionRequestedAudit, PersonVisitorUnlinkedAudit};
use super::{audit_context, InsightsAppState};
use crate::persons::deletion::sha256_hex;
use crate::persons::types::*;
use crate::persons::PersonService;

/// The operation name an assistant must get a person's confirmation for.
pub const DELETE_ANALYTICS_PERSON_OPERATION: &str = "delete_analytics_person";

#[derive(OpenApi)]
#[openapi(
    paths(
        search_analytics_persons,
        get_analytics_person,
        get_analytics_person_timeline,
        unlink_analytics_visitor,
        delete_analytics_person,
        list_analytics_person_deletions,
        get_analytics_person_deletion,
    ),
    components(schemas(
        PersonSearchField,
        PersonSummary,
        PersonSearchResponse,
        PersonSelector,
        PersonDevice,
        FirstTouch,
        FirstConversion,
        PersonProfile,
        TimelineKind,
        DeviceLabel,
        TimelineDetail,
        TimelineItem,
        UnavailableSource,
        TimelineResponse,
        UnlinkVisitorRequest,
        UnlinkVisitorResponse,
        CreatePersonDeletionRequest,
        PersonDeletionStatus,
        PersonDeletionResponse,
        PersonDeletionListResponse,
    ))
)]
pub struct PersonsApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/analytics/persons",
            get(search_analytics_persons),
        )
        .route(
            "/projects/{project_id}/analytics/persons/profile",
            get(get_analytics_person),
        )
        .route(
            "/projects/{project_id}/analytics/persons/timeline",
            get(get_analytics_person_timeline),
        )
        .route(
            "/projects/{project_id}/analytics/persons/unlink",
            post(unlink_analytics_visitor),
        )
        .route(
            "/projects/{project_id}/analytics/persons/deletions",
            get(list_analytics_person_deletions).post(delete_analytics_person),
        )
        .route(
            "/projects/{project_id}/analytics/persons/deletions/{deletion_id}",
            get(get_analytics_person_deletion),
        )
}

/// Search persons.
///
/// Answers "who is ada@example.com?" or "which users are on the pro plan?".
/// Matches the app's `user_id` (exact or prefix), the `email` trait
/// (case-insensitive, exact), `customer_ref` (exact), `plan` (exact) and
/// `name` (substring, identified visitors only). Visitors sharing a `user_id`
/// come back as one person with their visitor count. Matching reads the
/// 5,000 most recently seen matching visitors; `truncated` says more matched
/// (narrow the query to reach the rest). Example:
/// `GET /projects/12/analytics/persons?q=ada@example.com&field=email`.
#[utoipa::path(
    tag = "Persons",
    get,
    path = "/projects/{project_id}/analytics/persons",
    operation_id = "search_analytics_persons",
    params(("project_id" = i32, Path, description = "Project ID"), PersonSearchQuery),
    responses(
        (status = 200, description = "Matching persons, most recently seen first", body = PersonSearchResponse),
        (status = 400, description = "Empty or too long query, or an invalid page"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn search_analytics_persons(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PersonSearchQuery>,
) -> Result<impl IntoResponse, Problem> {
    // A machine token never reads a person's data.
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(state.persons.search(project_id, &query).await?))
}

/// Read a person's profile.
///
/// Answers "what do we know about this user?": every device (visitor) with
/// its browser, OS and when it was seen, the traits set by `identify`, and the
/// first touch: the first visit's referrer, channel and campaign, and the
/// first conversion with the time it took. Give exactly one of `user_id` and
/// `visitor_id`. Example:
/// `GET /projects/12/analytics/persons/profile?user_id=u_123`.
#[utoipa::path(
    tag = "Persons",
    get,
    path = "/projects/{project_id}/analytics/persons/profile",
    operation_id = "get_analytics_person",
    params(("project_id" = i32, Path, description = "Project ID"), PersonSelector),
    responses(
        (status = 200, description = "The person", body = PersonProfile),
        (status = 400, description = "Neither or both of user_id and visitor_id"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 404, description = "No visitor carries this user_id, or the visitor does not exist"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_analytics_person(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(selector): Query<PersonSelector>,
) -> Result<impl IntoResponse, Problem> {
    // A machine token never reads a person's data.
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let key =
        PersonService::selector(project_id, selector.user_id.as_deref(), selector.visitor_id)?;
    Ok(Json(state.persons.profile(project_id, &key).await?))
}

/// Read a person's timeline.
///
/// Answers "what did this user do before they churned / hit the error /
/// paid?": page views labelled by device, custom events, conversions, survey
/// responses, flag evaluations, errors, replays, emails sent, opened and
/// clicked, and revenue, newest first. Errors need `error_tracking:read` and
/// emails `emails:read`; without them they are listed in
/// `unavailable_sources`. Bounded to a window (default the last
/// 90 days, at most 366) and paginated with `cursor`. Sources that cannot be
/// linked (no goals defined, no `email` or `customer_ref` trait) are listed
/// in `unavailable_sources` with the reason. Called by the assistant, the
/// timeline leaves out payments (listed in `unavailable_sources`): the
/// revenue tools it can use show totals only. Example:
/// `GET /projects/12/analytics/persons/timeline?user_id=u_123&limit=50`.
#[utoipa::path(
    tag = "Persons",
    get,
    path = "/projects/{project_id}/analytics/persons/timeline",
    operation_id = "get_analytics_person_timeline",
    params(("project_id" = i32, Path, description = "Project ID"), TimelineQuery),
    responses(
        (status = 200, description = "One page of the person's timeline, newest first", body = TimelineResponse),
        (status = 400, description = "Invalid selector, window, limit or cursor"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 404, description = "Person not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_analytics_person_timeline(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<TimelineQuery>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
) -> Result<impl IntoResponse, Problem> {
    // A machine token never reads a person's data.
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let reader = if ai_call.is_some() {
        TimelineReader::Assistant
    } else {
        TimelineReader::Api
    };
    let access = TimelineAccess {
        emails: may_read_emails(&auth, project_id, &state).await.is_ok(),
        errors: may_read_errors(&auth, project_id, &state).await.is_ok(),
    };
    Ok(Json(
        state
            .persons
            .timeline(project_id, &query, reader, access)
            .await?,
    ))
}

/// Whether the caller holds `emails:read` on the project, decided exactly as
/// a guarded email endpoint would.
async fn may_read_emails(
    auth: &AuthContext,
    project_id: i32,
    state: &InsightsAppState,
) -> Result<(), Problem> {
    project_permission_guard!(auth, EmailsRead, project_id, &state.project_access_checker);
    Ok(())
}

/// Likewise for `error_tracking:read`. Error titles quote exception
/// messages, so every analytics read that returns them checks it.
pub(super) async fn may_read_errors(
    auth: &AuthContext,
    project_id: i32,
    state: &InsightsAppState,
) -> Result<(), Problem> {
    project_permission_guard!(
        auth,
        ErrorTrackingRead,
        project_id,
        &state.project_access_checker
    );
    Ok(())
}

/// Unlink a visitor from its person.
///
/// Undoes a wrong `identify`: clears the visitor's `user_id`, so it becomes
/// an anonymous person again and stops counting towards the user it was
/// linked to. Nothing else is rewritten. Example body: `{"visitor_id": 4812}`.
#[utoipa::path(
    tag = "Persons",
    post,
    path = "/projects/{project_id}/analytics/persons/unlink",
    operation_id = "unlink_analytics_visitor",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = UnlinkVisitorRequest,
    responses(
        (status = 200, description = "The visitor and the user id it carried before", body = UnlinkVisitorResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:write)"),
        (status = 404, description = "Visitor not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn unlink_analytics_visitor(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<UnlinkVisitorRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsWrite,
        project_id,
        &state.project_access_checker
    );
    let response = state
        .persons
        .unlink_visitor(project_id, request.visitor_id)
        .await?;
    let audit = PersonVisitorUnlinkedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        visitor_id: response.visitor_id,
        previous_user_id_sha256: response.previous_user_id.as_deref().map(sha256_hex),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            visitor_id = response.visitor_id,
            error = %e,
            "Failed to write the audit log for unlinking a visitor"
        );
    }
    Ok(Json(response))
}

/// Delete a person and all their analytics data.
///
/// For a data-subject request, in the background. The person is every
/// visitor carrying the `user_id`; a `visitor_id` that carries a `user_id`
/// stands for that whole person, an anonymous one for itself. Deleted: the
/// visitors, their events, session replays, error events, request logs
/// (PostgreSQL and ClickHouse), request sessions, web-vitals samples, and
/// sent emails addressed only to their `email` trait. Redacted: shared
/// emails lose their address and their opens and clicks; error groups
/// opened by one of their events lose the title and message taken from it,
/// and the in-app notifications that repeated it are deleted. Anonymised and
/// kept for accounting: revenue records of their `customer_ref` trait keep
/// amount, currency and time without any customer reference or payload; AI
/// usage keeps its cost without their `user:` tag. Returns `202` with a
/// deletion whose counts and status to poll with
/// `get_analytics_person_deletion`. Irreversible: an assistant must get a
/// person's confirmation first. Example body: `{"user_id": "u_123"}`.
#[utoipa::path(
    tag = "Persons",
    post,
    path = "/projects/{project_id}/analytics/persons/deletions",
    operation_id = "delete_analytics_person",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = CreatePersonDeletionRequest,
    responses(
        (status = 202, description = "Deletion queued", body = PersonDeletionResponse),
        (status = 400, description = "Neither or both of user_id and visitor_id"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics_persons:delete), or an assistant call without a person's confirmation"),
        (status = 404, description = "No visitor carries this user_id, or the visitor does not exist"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_analytics_person(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    confirmation: Option<Extension<temps_core::ai_tool_call::ConfirmedAiWrite>>,
    Path(project_id): Path<i32>,
    Json(request): Json<CreatePersonDeletionRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsPersonsDelete,
        project_id,
        &state.project_access_checker
    );
    temps_core::ai_tool_call::require_human_confirmation(
        ai_call.as_ref().map(|m| &m.0),
        confirmation.as_ref().map(|m| &m.0),
        DELETE_ANALYTICS_PERSON_OPERATION,
    )?;
    let key = PersonService::selector(project_id, request.user_id.as_deref(), request.visitor_id)?;
    let queued = state
        .deletions
        .queue(project_id, &key, auth.user_id_opt())
        .await?;
    let deletion = queued.deletion;
    // The person the job resolved to: a visitor_id request for an
    // identified visitor deletes the whole person, named by its user id.
    let audit = PersonDeletionRequestedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        deletion_id: deletion.id,
        subject_kind: deletion.subject_kind.clone(),
        user_id_sha256: queued.user_id_sha256,
        visitors_requested: deletion.visitors_requested,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            deletion_id = deletion.id,
            error = %e,
            "Failed to write the audit log for a person deletion request"
        );
    }
    Ok((StatusCode::ACCEPTED, Json(deletion)))
}

/// List person deletions.
///
/// Answers "were the data-subject requests carried out?": every deletion of
/// the project, newest first, with its status and what it deleted. Example:
/// `GET /projects/12/analytics/persons/deletions?page_size=20`.
#[utoipa::path(
    tag = "Persons",
    get,
    path = "/projects/{project_id}/analytics/persons/deletions",
    operation_id = "list_analytics_person_deletions",
    params(("project_id" = i32, Path, description = "Project ID"), PageQuery),
    responses(
        (status = 200, description = "Deletions, newest first", body = PersonDeletionListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_analytics_person_deletions(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PageQuery>,
) -> Result<impl IntoResponse, Problem> {
    // A machine token never reads a person's data.
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(
        state
            .deletions
            .list(project_id, query.page, query.page_size)
            .await?,
    ))
}

/// Read one person deletion.
///
/// Answers "is the deletion done?": `pending`, `running`, `completed` or
/// `failed` (with `last_error`), how many visitors, events and replays it
/// deleted, and when a `pending` job that failed a pass is retried
/// (`retry_after`). Example: `GET /projects/12/analytics/persons/deletions/7`.
#[utoipa::path(
    tag = "Persons",
    get,
    path = "/projects/{project_id}/analytics/persons/deletions/{deletion_id}",
    operation_id = "get_analytics_person_deletion",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deletion_id" = i32, Path, description = "Deletion ID")
    ),
    responses(
        (status = 200, description = "The deletion", body = PersonDeletionResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 404, description = "Deletion not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_analytics_person_deletion(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path((project_id, deletion_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    // A machine token never reads a person's data.
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(state.deletions.get(project_id, deletion_id).await?))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[tokio::test]
    async fn every_person_endpoint_requires_authentication() {
        for (method, uri, body) in [
            ("GET", "/projects/1/analytics/persons?q=ada", None),
            (
                "GET",
                "/projects/1/analytics/persons/profile?user_id=u",
                None,
            ),
            (
                "GET",
                "/projects/1/analytics/persons/timeline?user_id=u",
                None,
            ),
            (
                "POST",
                "/projects/1/analytics/persons/unlink",
                Some(r#"{"visitor_id":1}"#),
            ),
            (
                "POST",
                "/projects/1/analytics/persons/deletions",
                Some(r#"{"user_id":"u"}"#),
            ),
            ("GET", "/projects/1/analytics/persons/deletions", None),
            ("GET", "/projects/1/analytics/persons/deletions/3", None),
        ] {
            let (status, body) = send(state(empty_db()), method, uri, None, body, false).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
            assert_eq!(body["title"], "Authentication Required");
        }
    }

    #[tokio::test]
    async fn a_reader_cannot_unlink_or_delete() {
        let (status, body) = send(
            state(empty_db()),
            "POST",
            "/projects/1/analytics/persons/unlink",
            Some(reader()),
            Some(r#"{"visitor_id":1}"#),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["required_permission"], "analytics:write");

        let (status, body) = send(
            state(empty_db()),
            "POST",
            "/projects/1/analytics/persons/deletions",
            Some(reader()),
            Some(r#"{"user_id":"u"}"#),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["required_permission"], "analytics_persons:delete");
    }

    #[tokio::test]
    async fn a_deployment_token_cannot_delete_a_person() {
        let (status, _) = send(
            state(empty_db()),
            "POST",
            "/projects/1/analytics/persons/deletions",
            Some(deployment_token(1)),
            Some(r#"{"user_id":"u"}"#),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_deployment_token_cannot_read_a_persons_data() {
        for uri in [
            "/projects/1/analytics/persons?q=ada@example.com",
            "/projects/1/analytics/persons/profile?user_id=u-1",
            "/projects/1/analytics/persons/timeline?user_id=u-1",
            "/projects/1/analytics/persons/deletions",
            "/projects/1/analytics/persons/deletions/5",
        ] {
            let (status, body) = send(
                state(empty_db()),
                "GET",
                uri,
                Some(deployment_token(1)),
                None,
                false,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        }
    }

    #[tokio::test]
    async fn an_assistant_cannot_delete_a_person_without_confirmation() {
        let (status, body) = send(
            state(empty_db()),
            "POST",
            "/projects/1/analytics/persons/deletions",
            Some(admin()),
            Some(r#"{"user_id":"u"}"#),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn a_missing_selector_is_a_problem_details_400() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/analytics/persons/profile",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["title"], "Invalid Insights Request");
        assert!(body["detail"].as_str().unwrap().contains("project 1"));
    }

    /// No match and no project: a 404, like the capability endpoint, not
    /// an empty result.
    #[tokio::test]
    async fn searching_an_unknown_project_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            .append_query_results([vec![BTreeMap::from([(
                "found".to_string(),
                sea_orm::Value::from(false),
            )])]]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/404/analytics/persons?q=ana",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["detail"], "Project 404 not found");
    }

    #[tokio::test]
    async fn listing_deletions_of_an_unknown_project_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            .append_query_results([vec![BTreeMap::from([(
                "found".to_string(),
                sea_orm::Value::from(false),
            )])]]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/404/analytics/persons/deletions",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn an_unknown_deletion_is_a_problem_details_404_with_its_id() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/analytics/persons/deletions/42",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["title"], "Person Deletion Not Found");
        assert_eq!(body["detail"], "Person deletion 42 not found in project 1");
    }

    /// A job row as the queue's INSERT returns it.
    fn queued_job(
        subject_kind: &str,
        user_id_sha256: Option<String>,
    ) -> BTreeMap<String, sea_orm::Value> {
        let mut job = deletion_job_row();
        job.insert("subject_kind".to_string(), subject_kind.into());
        job.insert("user_id_sha256".to_string(), user_id_sha256.into());
        job
    }

    #[tokio::test]
    async fn a_deletion_by_visitor_id_audits_the_person_it_resolved_to() {
        let hash = crate::persons::deletion::sha256_hex("u-7");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // visitor 5 is identified: the whole person u-7 is deleted
            .append_query_results([vec![BTreeMap::from([(
                "user_id".to_string(),
                sea_orm::Value::from(Some("u-7".to_string())),
            )])]])
            .append_query_results([vec![
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(5))]),
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(6))]),
            ]])
            .append_query_results([vec![queued_job("user_id", Some(hash.clone()))]]);
        let audit = Arc::new(RecordingAuditLogger::default());
        let (status, body) = send(
            state_with_audit(db, audit.clone()),
            "POST",
            "/projects/1/analytics/persons/deletions",
            Some(admin()),
            Some(r#"{"visitor_id":5}"#),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let entries = audit.entries.lock().unwrap();
        let (operation, entry) = entries.first().expect("one audit entry");
        assert_eq!(operation, "ANALYTICS_PERSON_DELETION_REQUESTED");
        assert_eq!(entry["user_id_sha256"], hash);
        assert_eq!(entry["subject_kind"], "user_id");
    }

    fn deletion_job_row() -> BTreeMap<String, sea_orm::Value> {
        let now = chrono::Utc::now();
        BTreeMap::from([
            ("id".to_string(), sea_orm::Value::from(9)),
            ("project_id".to_string(), 1.into()),
            ("subject_kind".to_string(), "visitor".into()),
            ("user_id_sha256".to_string(), Option::<String>::None.into()),
            ("visitor_ids".to_string(), vec![5].into()),
            ("status".to_string(), "pending".into()),
            ("visitors_deleted".to_string(), 0.into()),
            ("events_deleted".to_string(), 0i64.into()),
            ("replays_deleted".to_string(), 0.into()),
            ("error_events_deleted".to_string(), 0i64.into()),
            ("request_logs_deleted".to_string(), 0i64.into()),
            ("sessions_deleted".to_string(), 0i64.into()),
            ("performance_metrics_deleted".to_string(), 0i64.into()),
            ("emails_deleted".to_string(), 0i64.into()),
            ("emails_redacted".to_string(), 0i64.into()),
            ("revenue_events_anonymized".to_string(), 0i64.into()),
            ("ai_usage_untagged".to_string(), 0i64.into()),
            ("error_groups_redacted".to_string(), 0i64.into()),
            ("notifications_deleted".to_string(), 0i64.into()),
            ("alarms_deleted".to_string(), 0i64.into()),
            ("emails_kept".to_string(), 0i64.into()),
            ("customer_refs_kept".to_string(), 0i64.into()),
            ("attempts".to_string(), 0.into()),
            ("last_error".to_string(), Option::<String>::None.into()),
            (
                "retry_after".to_string(),
                Option::<chrono::DateTime<chrono::Utc>>::None.into(),
            ),
            ("replica_pending".to_string(), Vec::<i32>::new().into()),
            ("created_at".to_string(), now.into()),
            (
                "started_at".to_string(),
                Option::<chrono::DateTime<chrono::Utc>>::None.into(),
            ),
            (
                "completed_at".to_string(),
                Option::<chrono::DateTime<chrono::Utc>>::None.into(),
            ),
        ])
    }

    #[tokio::test]
    async fn an_admin_queues_a_deletion_and_gets_202() {
        let job = deletion_job_row();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // visitor 5 is anonymous: it is its own person
            .append_query_results([vec![BTreeMap::from([(
                "user_id".to_string(),
                sea_orm::Value::from(Option::<String>::None),
            )])]])
            .append_query_results([vec![BTreeMap::from([(
                "id".to_string(),
                sea_orm::Value::from(5),
            )])]])
            .append_query_results([vec![job]]);
        let (status, body) = send(
            state(db),
            "POST",
            "/projects/1/analytics/persons/deletions",
            Some(admin()),
            Some(r#"{"visitor_id":5}"#),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["id"], 9);
        assert_eq!(body["status"], "pending");
        assert_eq!(body["visitors_requested"], 1);
    }
}
