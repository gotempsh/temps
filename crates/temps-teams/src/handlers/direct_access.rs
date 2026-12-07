// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! People's direct access to a project, managed by the project's owners and
//! admins (see [`crate::direct_access`]).

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use utoipa::{IntoParams, ToSchema};

use crate::direct_access::{
    AccessCaller, DirectAccessResponse, GrantDirectAccessRequest, MyProjectAccessResponse,
    ProjectPeopleResponse, ProjectUserSummary, UpdateDirectAccessRequest, UserLookupQuery,
};
use crate::role_permissions::fixed_role_permissions;

use super::project_access::grant_authz;
use super::TeamsAppState;

// ---------------------------------------------------------------------------
// Audit event types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct DirectAccessGrantedAudit {
    #[serde(flatten)]
    context: AuditContext,
    project_id: i32,
    target_user_id: i32,
    role: String,
    /// The grant was the project's first, restricting it to the people
    /// with access.
    restricted_project: bool,
    /// People made owners so that restriction could not lock them out.
    owners_added: Vec<i32>,
}

impl AuditOperation for DirectAccessGrantedAudit {
    fn operation_type(&self) -> String {
        "PROJECT_USER_ACCESS_GRANTED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[derive(Debug, Clone, Serialize)]
struct DirectAccessUpdatedAudit {
    #[serde(flatten)]
    context: AuditContext,
    project_id: i32,
    target_user_id: i32,
    previous_role: Option<String>,
    role: String,
    restricted_project: bool,
    owners_added: Vec<i32>,
}

impl AuditOperation for DirectAccessUpdatedAudit {
    fn operation_type(&self) -> String {
        "PROJECT_USER_ACCESS_UPDATED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[derive(Debug, Clone, Serialize)]
struct DirectAccessRevokedAudit {
    #[serde(flatten)]
    context: AuditContext,
    project_id: i32,
    target_user_id: i32,
    previous_role: Option<String>,
}

impl AuditOperation for DirectAccessRevokedAudit {
    fn operation_type(&self) -> String {
        "PROJECT_USER_ACCESS_REVOKED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

pub(crate) fn router() -> Router<Arc<TeamsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/access/me",
            get(get_my_project_access),
        )
        .route(
            "/projects/{project_id}/access/lookup",
            get(lookup_project_user),
        )
        .route(
            "/projects/{project_id}/access/users",
            get(list_project_people).post(grant_direct_access),
        )
        .route(
            "/projects/{project_id}/access/users/{user_id}",
            patch(update_direct_access).delete(revoke_direct_access),
        )
}

/// The caller as the direct-access service needs it.
fn access_caller(auth: &temps_auth::context::AuthContext) -> AccessCaller {
    AccessCaller {
        user_id: auth.user_id(),
        authz: grant_authz(auth),
        instance_permissions: fixed_role_permissions(temps_entities::TeamRole::Owner)
            .into_iter()
            .filter(|p| auth.has_permission(p))
            .collect(),
    }
}

fn audit_context(
    auth: &temps_auth::context::AuthContext,
    metadata: &RequestMetadata,
) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

#[derive(Debug, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListProjectPeopleQuery {
    /// 1-indexed page.
    pub page: Option<u64>,
    /// Default 20, max 100.
    pub page_size: Option<u64>,
}

/// What you may do on a project: your role on it, every permission you hold
/// there, and whether you may share it.
#[utoipa::path(
    tag = "Teams",
    get,
    path = "/projects/{project_id}/access/me",
    params(("project_id" = i32, Path)),
    responses(
        (status = 200, description = "Your access to the project", body = MyProjectAccessResponse),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "Insufficient permissions or no access to this project"),
        (status = 404, description = "Project not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_my_project_access(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsRead);
    project_scope_guard!(auth, project_id);
    let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> = Some(state.checker.clone());
    project_access_guard!(auth, project_id, checker);
    let access = state
        .direct_access
        .my_access(&access_caller(&auth), project_id)
        .await?;
    Ok(Json(access))
}

/// Who can reach a project: each person's name, their highest role, their
/// direct access and who gave it, and the teams they reach it through.
/// Visible to everyone with access to the project.
#[utoipa::path(
    tag = "Teams",
    get,
    path = "/projects/{project_id}/access/users",
    params(("project_id" = i32, Path), ListProjectPeopleQuery),
    responses(
        (status = 200, description = "People with access", body = ProjectPeopleResponse),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "Insufficient permissions or no access to this project"),
        (status = 404, description = "Project not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_project_people(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ListProjectPeopleQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsRead);
    project_scope_guard!(auth, project_id);
    let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> = Some(state.checker.clone());
    project_access_guard!(auth, project_id, checker);
    let people = state
        .direct_access
        .list_people(project_id, query.page, query.page_size)
        .await?;
    Ok(Json(people))
}

/// Find one person to share a project with, by their exact email or name.
/// Only for someone who may manage the project's access; answers the
/// person's id and name and nothing else. There is no listing or search.
#[utoipa::path(
    tag = "Teams",
    get,
    path = "/projects/{project_id}/access/lookup",
    params(("project_id" = i32, Path), UserLookupQuery),
    responses(
        (status = 200, description = "The person", body = ProjectUserSummary),
        (status = 400, description = "Neither or both of `email` and `name` given"),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "You may not manage this project's access"),
        (status = 404, description = "Project not found, or no user matches"),
        (status = 409, description = "More than one user has that name (or email)"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn lookup_project_user(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<UserLookupQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsWrite);
    project_scope_guard!(auth, project_id);
    let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> = Some(state.checker.clone());
    project_access_guard!(auth, project_id, checker);
    let user = state
        .direct_access
        .lookup_user(&access_caller(&auth), project_id, &query)
        .await?;
    Ok(Json(user))
}

/// Give one person access to a project, with a role no higher than your own.
///
/// On a project with no access grants yet (open to everyone), its creator
/// may do this too: the project becomes restricted to the people with
/// access, and the creator is made its owner. Instance administrators are
/// not bound by your-own-role or owner rules; when one restricts a project,
/// its recorded creator is kept as owner unless they are the person being
/// given a role here, in which case that role is the one they get.
#[utoipa::path(
    tag = "Teams",
    post,
    path = "/projects/{project_id}/access/users",
    params(("project_id" = i32, Path)),
    request_body = GrantDirectAccessRequest,
    responses(
        (status = 201, description = "Access given", body = DirectAccessResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "You may not manage this project's access, or the role is above your own"),
        (status = 404, description = "Project or user not found"),
        (status = 409, description = "The person already has direct access (`project-direct-access-exists`; change it with PATCH), or, for anyone but an instance administrator, the grant would restrict the project with no owner (`project-last-owner`, as when a creator gives themselves a role below owner)"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn grant_direct_access(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<GrantDirectAccessRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsWrite);
    project_scope_guard!(auth, project_id);
    let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> = Some(state.checker.clone());
    project_access_guard!(auth, project_id, checker);
    let target_user_id = req.user_id;
    let role = req.role.to_string();
    let change = state
        .direct_access
        .grant(&access_caller(&auth), project_id, req)
        .await?;
    let audit = DirectAccessGrantedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        target_user_id,
        role,
        restricted_project: change.restricted_project,
        owners_added: change.owners_added.clone(),
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, project_id, target_user_id, "teams: failed to write direct access grant audit log");
    }
    let access = change.access.ok_or_else(|| {
        temps_core::error_builder::internal_server_error()
            .detail(format!(
                "Direct access for user {target_user_id} on project {project_id} was granted but could not be read back"
            ))
            .build()
    })?;
    Ok((StatusCode::CREATED, Json(access)))
}

/// Change a person's role on a project. Neither the new role nor the one it
/// replaces may be above your own, and a restricted project keeps an owner.
/// Instance administrators are not bound by either rule.
#[utoipa::path(
    tag = "Teams",
    patch,
    path = "/projects/{project_id}/access/users/{user_id}",
    params(("project_id" = i32, Path), ("user_id" = i32, Path)),
    request_body = UpdateDirectAccessRequest,
    responses(
        (status = 200, description = "Role changed", body = DirectAccessResponse),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "You may not manage this project's access, or a role involved is above your own"),
        (status = 404, description = "Project not found, or the person has no direct access"),
        (status = 409, description = "The change would take away the last owner of a restricted project (`project-last-owner`); never for an instance administrator"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_direct_access(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path((project_id, user_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<UpdateDirectAccessRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsWrite);
    project_scope_guard!(auth, project_id);
    let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> = Some(state.checker.clone());
    project_access_guard!(auth, project_id, checker);
    let change = state
        .direct_access
        .update(&access_caller(&auth), project_id, user_id, req.role)
        .await?;
    let audit = DirectAccessUpdatedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        target_user_id: user_id,
        previous_role: change.previous_role.map(|r| r.to_string()),
        role: req.role.to_string(),
        restricted_project: change.restricted_project,
        owners_added: change.owners_added.clone(),
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, project_id, user_id, "teams: failed to write direct access update audit log");
    }
    let access = change.access.ok_or_else(|| {
        temps_core::error_builder::internal_server_error()
            .detail(format!(
                "Direct access for user {user_id} on project {project_id} was changed but could not be read back"
            ))
            .build()
    })?;
    Ok(Json(access))
}

/// Take away a person's direct access to a project. Their role may not be
/// above your own, and a restricted project keeps an owner. Instance
/// administrators are not bound by either rule.
#[utoipa::path(
    tag = "Teams",
    delete,
    path = "/projects/{project_id}/access/users/{user_id}",
    params(("project_id" = i32, Path), ("user_id" = i32, Path)),
    responses(
        (status = 204, description = "Access taken away"),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "You may not manage this project's access, or their role is above your own"),
        (status = 404, description = "Project not found, or the person has no direct access"),
        (status = 409, description = "The change would take away the last owner of a restricted project (`project-last-owner`); never for an instance administrator"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn revoke_direct_access(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path((project_id, user_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsWrite);
    project_scope_guard!(auth, project_id);
    let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> = Some(state.checker.clone());
    project_access_guard!(auth, project_id, checker);
    let change = state
        .direct_access
        .revoke(&access_caller(&auth), project_id, user_id)
        .await?;
    let audit = DirectAccessRevokedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        target_user_id: user_id,
        previous_role: change.previous_role.map(|r| r.to_string()),
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, project_id, user_id, "teams: failed to write direct access revoke audit log");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::Request;
    use sea_orm::EntityTrait;
    use serde_json::{json, Value};
    use temps_auth::context::AuthContext;
    use temps_auth::permissions::Role;
    use temps_entities::{users, TeamRole};
    use tower::ServiceExt;

    use super::*;
    use crate::checker::TeamProjectAccessChecker;
    use crate::direct_access::ProjectDirectAccessService;
    use crate::service::DefaultTeamService;

    #[derive(Default)]
    struct RecordingAudit {
        records: Mutex<Vec<(String, Value)>>,
    }

    impl RecordingAudit {
        fn operations(&self) -> Vec<(String, Value)> {
            self.records.lock().map(|r| r.clone()).unwrap_or_default()
        }
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let body: Value = serde_json::from_str(&operation.serialize()?).unwrap_or(Value::Null);
            if let Ok(mut records) = self.records.lock() {
                records.push((operation.operation_type(), body));
            }
            Ok(())
        }
    }

    struct AllowSensitive;

    #[async_trait::async_trait]
    impl temps_core::SensitiveActionAuthorizer for AllowSensitive {
        async fn authorize(
            &self,
            _action: &temps_core::SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<
            temps_core::SensitiveActionDecision,
            temps_core::SensitiveActionAuthorizationError,
        > {
            Ok(temps_core::SensitiveActionDecision::Allow)
        }
    }

    fn app(db: Arc<sea_orm::DatabaseConnection>, audit: Arc<RecordingAudit>) -> Router {
        let checker = Arc::new(TeamProjectAccessChecker::new(db.clone()));
        super::super::router(Arc::new(TeamsAppState::new(
            Arc::new(DefaultTeamService::new(db.clone()).with_checker(checker.clone())),
            audit,
            checker.clone(),
            Arc::new(AllowSensitive),
            Arc::new(ProjectDirectAccessService::new(db, checker)),
        )))
    }

    /// No query results: a request that reached the database would fail on
    /// it, so a 401 or 403 here can only come from the guards.
    fn guarded_app() -> Router {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        app(db, Arc::new(RecordingAudit::default()))
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".into(),
            user_agent: "test".into(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".into(),
            scheme: "http".into(),
            host: "localhost".into(),
            is_secure: false,
        }
    }

    async fn send(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
        auth: Option<AuthContext>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let mut request = request
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .expect("request");
        request.extensions_mut().insert(metadata());
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    fn session_user(id: i32) -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id,
            name: format!("user {id}"),
            email: format!("user{id}@example.test"),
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
        }
    }

    type Route = (&'static str, &'static str, Option<Value>);

    fn routes() -> Vec<Route> {
        let grant = json!({"user_id": 3, "role": "viewer"});
        vec![
            ("GET", "/projects/2/access/me", None),
            ("GET", "/projects/2/access/users", None),
            (
                "GET",
                "/projects/2/access/lookup?email=a@example.test",
                None,
            ),
            ("POST", "/projects/2/access/users", Some(grant)),
            (
                "PATCH",
                "/projects/2/access/users/3",
                Some(json!({"role": "viewer"})),
            ),
            ("DELETE", "/projects/2/access/users/3", None),
        ]
    }

    #[tokio::test]
    async fn every_route_requires_a_signed_in_caller() {
        for (method, uri, body) in routes() {
            let (status, _) = send(guarded_app(), method, uri, body, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn deployment_tokens_are_refused() {
        for (method, uri, body) in routes() {
            let token = AuthContext::new_deployment_token(
                1,
                None,
                None,
                2,
                "deploy".into(),
                vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
            );
            let (status, problem) = send(guarded_app(), method, uri, body, Some(token)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_eq!(
                problem["type"], "https://temps.sh/probs/insufficient-permissions",
                "{method} {uri}"
            );
        }
    }

    /// A read-only instance role may look at who has access but never look
    /// people up or change anyone's access.
    #[tokio::test]
    async fn readers_cannot_look_up_or_change_access() {
        for (method, uri, body) in routes().into_iter().skip(2) {
            let reader = AuthContext::new_session(session_user(5), Role::Reader);
            let (status, problem) = send(guarded_app(), method, uri, body, Some(reader)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_eq!(
                problem["required_permission"], "projects:write",
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn owners_share_through_the_api_and_every_change_is_audited() {
        let Some(fx) = crate::direct_access::tests::fixture().await else {
            return;
        };
        let ana = fx.user("Ana").await;
        let bo = fx.user("Bo").await;
        let outsider = fx.user("Outsider").await;
        let project = fx.project("app", Some(ana)).await;
        let model = |id: i32| {
            let db = fx.db.clone();
            async move {
                users::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .expect("read user")
                    .expect("user exists")
            }
        };
        let session = |user: users::Model| Some(AuthContext::new_session(user, Role::User));
        let (ana_m, bo_m, out_m) = (model(ana).await, model(bo).await, model(outsider).await);
        let audit = Arc::new(RecordingAudit::default());
        let app = || app(fx.db.clone(), audit.clone());
        let base = format!("/projects/{project}/access");

        // Ana finds Bo by email and shares the project with him.
        let (status, found) = send(
            app(),
            "GET",
            &format!("{base}/lookup?email=BO@example.test"),
            None,
            session(ana_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{found}");
        assert_eq!(found, json!({"id": bo, "name": "Bo"}));

        let (status, granted) = send(
            app(),
            "POST",
            &format!("{base}/users"),
            Some(json!({"user_id": bo, "role": "viewer"})),
            session(ana_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{granted}");
        assert_eq!(granted["user"], json!({"id": bo, "name": "Bo"}));
        assert_eq!(granted["role"], "viewer");
        assert_eq!(granted["granted_by"], json!({"id": ana, "name": "Ana"}));

        // Bo sees his access and who else has it, with names...
        let (status, me) = send(
            app(),
            "GET",
            &format!("{base}/me"),
            None,
            session(bo_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{me}");
        assert_eq!(me["role"], "viewer");
        assert_eq!(me["restricted"], true);
        assert_eq!(me["can_manage_access"], false);
        let (status, people) = send(
            app(),
            "GET",
            &format!("{base}/users"),
            None,
            session(bo_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{people}");
        assert_eq!(people["total"], 2);
        assert_eq!(people["created_by"]["name"], "Ana");
        let names: Vec<&str> = people["people"]
            .as_array()
            .expect("people")
            .iter()
            .filter_map(|p| p["user"]["name"].as_str())
            .collect();
        assert!(names.contains(&"Ana") && names.contains(&"Bo"), "{names:?}");
        assert!(
            !people.to_string().contains("@example.test"),
            "no emails: {people}"
        );

        // ...but may neither look people up nor share.
        let (status, problem) = send(
            app(),
            "GET",
            &format!("{base}/lookup?email=outsider@example.test"),
            None,
            session(bo_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        let (status, _) = send(
            app(),
            "POST",
            &format!("{base}/users"),
            Some(json!({"user_id": outsider, "role": "viewer"})),
            session(bo_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Someone outside the now restricted project sees none of it.
        let (status, problem) =
            send(app(), "GET", &format!("{base}/users"), None, session(out_m)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");

        // Ana cannot leave her project ownerless.
        let (status, problem) = send(
            app(),
            "DELETE",
            &format!("{base}/users/{ana}"),
            None,
            session(ana_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{problem}");
        assert_eq!(problem["type"], "https://temps.sh/probs/project-last-owner");

        let (status, changed) = send(
            app(),
            "PATCH",
            &format!("{base}/users/{bo}"),
            Some(json!({"role": "deployer"})),
            session(ana_m.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(changed["role"], TeamRole::Deployer.to_string());
        let (status, _) = send(
            app(),
            "DELETE",
            &format!("{base}/users/{bo}"),
            None,
            session(ana_m),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let audited = audit.operations();
        let ops: Vec<&str> = audited.iter().map(|(op, _)| op.as_str()).collect();
        assert_eq!(
            ops,
            vec![
                "PROJECT_USER_ACCESS_GRANTED",
                "PROJECT_USER_ACCESS_UPDATED",
                "PROJECT_USER_ACCESS_REVOKED"
            ]
        );
        let granted = &audited[0].1;
        assert_eq!(granted["project_id"], project);
        assert_eq!(granted["target_user_id"], bo);
        assert_eq!(granted["user_id"], ana);
        assert_eq!(granted["role"], "viewer");
        assert_eq!(granted["restricted_project"], true);
        assert_eq!(granted["owners_added"], json!([ana]));
        assert_eq!(audited[1].1["previous_role"], "viewer");
        assert_eq!(audited[1].1["role"], "deployer");
        assert_eq!(audited[2].1["previous_role"], "deployer");
    }
}
