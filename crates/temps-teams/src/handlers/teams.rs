// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_auth::permissions::Role;
use temps_auth::RequireAuth;
use temps_auth::{permission_guard, require_sensitive_action};
use temps_core::problemdetails::Problem;
use temps_core::SensitiveAction;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use temps_entities::teams;

use super::project_access::grant_authz;
use utoipa::ToSchema;

use crate::service::{
    CreateTeamMemberRequest, CreateTeamRequest, GrantAuthz, ProjectAccessResponse,
    TeamMemberResponse, UpdateMemberRoleRequest, UpdateTeamRequest,
};

use super::TeamsAppState;

// ---------------------------------------------------------------------------
// Audit event types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct TeamCreatedAudit {
    #[serde(flatten)]
    context: AuditContext,
    team_id: i32,
    slug: String,
}

impl AuditOperation for TeamCreatedAudit {
    fn operation_type(&self) -> String {
        "TEAM_CREATED".to_string()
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
struct TeamUpdatedAudit {
    #[serde(flatten)]
    context: AuditContext,
    team_id: i32,
}

impl AuditOperation for TeamUpdatedAudit {
    fn operation_type(&self) -> String {
        "TEAM_UPDATED".to_string()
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
struct TeamDeletedAudit {
    #[serde(flatten)]
    context: AuditContext,
    team_id: i32,
}

impl AuditOperation for TeamDeletedAudit {
    fn operation_type(&self) -> String {
        "TEAM_DELETED".to_string()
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
struct TeamMemberAddedAudit {
    #[serde(flatten)]
    context: AuditContext,
    team_id: i32,
    target_user_id: i32,
    role: String,
}

impl AuditOperation for TeamMemberAddedAudit {
    fn operation_type(&self) -> String {
        "TEAM_MEMBER_ADDED".to_string()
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
struct TeamMemberRemovedAudit {
    #[serde(flatten)]
    context: AuditContext,
    team_id: i32,
    target_user_id: i32,
}

impl AuditOperation for TeamMemberRemovedAudit {
    fn operation_type(&self) -> String {
        "TEAM_MEMBER_REMOVED".to_string()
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
struct TeamMemberRoleUpdatedAudit {
    #[serde(flatten)]
    context: AuditContext,
    team_id: i32,
    target_user_id: i32,
    role: String,
}

impl AuditOperation for TeamMemberRoleUpdatedAudit {
    fn operation_type(&self) -> String {
        "TEAM_MEMBER_ROLE_UPDATED".to_string()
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
        .route("/teams", get(list_teams).post(create_team))
        .route(
            "/teams/{team_id}",
            get(get_team).patch(update_team).delete(delete_team),
        )
        .route(
            "/teams/{team_id}/members",
            get(list_team_members).post(add_team_member),
        )
        .route(
            "/teams/{team_id}/members/{user_id}",
            get(get_team_member)
                .patch(update_team_member_role)
                .delete(remove_team_member),
        )
        .route("/teams/{team_id}/projects", get(list_team_projects))
}

// ---------------------------------------------------------------------------
// Response DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TeamResponse {
    pub id: i32,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub created_by: i32,
    /// Set when this team holds that project's direct access: the people
    /// its owners shared it with, managed through
    /// `/projects/{project_id}/access/users`.
    pub project_id: Option<i32>,
    #[schema(example = "2026-07-30T12:15:47.609192Z")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[schema(example = "2026-07-30T12:15:47.609192Z")]
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl From<teams::Model> for TeamResponse {
    fn from(m: teams::Model) -> Self {
        Self {
            id: m.id,
            name: m.name,
            slug: m.slug,
            description: m.description,
            created_by: m.created_by,
            project_id: m.project_id,
            created_at: m.created_at,
            updated_at: m.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TeamListResponse {
    pub teams: Vec<TeamResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ListTeamsQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

#[utoipa::path(
    tag = "Teams",
    get,
    path = "/teams",
    params(
        ("page" = Option<u64>, Query, description = "1-indexed page"),
        ("page_size" = Option<u64>, Query, description = "default 20, max 100"),
    ),
    responses(
        (status = 200, description = "Paginated teams", body = TeamListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_teams(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Query(q): Query<ListTeamsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersRead);
    let (items, total) = state.team_service.list_teams(q.page, q.page_size).await?;
    let page = temps_core::pagination::clamp_page(q.page);
    let page_size = q
        .page_size
        .unwrap_or(crate::service::DEFAULT_PAGE_SIZE)
        .clamp(1, crate::service::MAX_PAGE_SIZE);
    Ok(Json(TeamListResponse {
        teams: items.into_iter().map(TeamResponse::from).collect(),
        total,
        page,
        page_size,
    }))
}

#[utoipa::path(
    tag = "Teams",
    post,
    path = "/teams",
    request_body = CreateTeamRequest,
    responses(
        (status = 201, description = "Team created", body = TeamResponse),
        (status = 400, description = "Validation error"),
        (status = 403, description = "Insufficient permissions"),
        (status = 409, description = "Slug already taken"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_team(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<CreateTeamRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersWrite);
    let team = state.team_service.create_team(auth.user_id(), req).await?;

    let audit = TeamCreatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        team_id: team.id,
        slug: team.slug.clone(),
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, "teams: failed to write team create audit log");
    }

    Ok((StatusCode::CREATED, Json(TeamResponse::from(team))))
}

#[utoipa::path(
    tag = "Teams",
    get,
    path = "/teams/{team_id}",
    params(("team_id" = i32, Path, description = "Team id")),
    responses(
        (status = 200, description = "Team", body = TeamResponse),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Team not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_team(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(team_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersRead);
    let team = state.team_service.get_team(team_id).await?;
    Ok(Json(TeamResponse::from(team)))
}

#[utoipa::path(
    tag = "Teams",
    patch,
    path = "/teams/{team_id}",
    params(("team_id" = i32, Path, description = "Team id")),
    request_body = UpdateTeamRequest,
    responses(
        (status = 200, description = "Updated team", body = TeamResponse),
        (status = 400, description = "Validation error"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Team not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_team(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(team_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<UpdateTeamRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersWrite);
    let team = state.team_service.update_team(team_id, req).await?;

    let audit = TeamUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        team_id,
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, "teams: failed to write team update audit log");
    }

    Ok(Json(TeamResponse::from(team)))
}

#[utoipa::path(
    tag = "Teams",
    delete,
    path = "/teams/{team_id}",
    params(("team_id" = i32, Path, description = "Team id")),
    responses(
        (status = 204, description = "Team deleted"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Team not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_team(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(team_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersDelete);
    require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DeleteTeam { team_id },
    )
    .await?;
    // Deleting a team cascades away its project grants. The service refuses
    // when that would strip a project's last grant and silently re-open it,
    // unless the caller is an instance admin — the same bar `revoke` sets.
    let authz = if auth.is_admin() || auth.has_role(&Role::PlatformAdmin) {
        GrantAuthz::instance_admin()
    } else {
        GrantAuthz::project_scoped()
    };
    let cascaded = state.team_service.delete_team(team_id, &authz).await?;
    let audit = TeamDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        team_id,
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, "teams: failed to write team delete audit log");
    }
    // Without these, the trail shows only TEAM_DELETED and never says which
    // projects stopped being reachable through it.
    for grant in cascaded {
        let revoked = crate::handlers::project_access::ProjectAccessRevokedAudit {
            context: AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            project_id: grant.project_id,
            team_id: grant.team_id,
        };
        if let Err(e) = state.audit.create_audit_log(&revoked).await {
            tracing::error!(
                error = %e,
                project_id = grant.project_id,
                team_id = grant.team_id,
                "teams: failed to audit a grant removed by team deletion"
            );
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    tag = "Teams",
    get,
    path = "/teams/{team_id}/members",
    params(("team_id" = i32, Path)),
    responses(
        (status = 200, description = "Members", body = [TeamMemberResponse]),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Team not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_team_members(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(team_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersRead);
    let members = state.team_service.list_members(team_id).await?;
    let responses: Result<Vec<_>, _> = members
        .into_iter()
        .map(TeamMemberResponse::from_team_member)
        .collect();
    Ok(Json(responses.map_err(Problem::from)?))
}

#[utoipa::path(
    tag = "Teams",
    post,
    path = "/teams/{team_id}/members",
    params(("team_id" = i32, Path)),
    request_body = CreateTeamMemberRequest,
    responses(
        (status = 201, description = "Member added", body = TeamMemberResponse),
        (status = 400, description = "The team holds a project's direct access; only an instance administrator changes its members here (others use /projects/{project_id}/access/users)"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Team not found"),
        (status = 409, description = "User already a member"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn add_team_member(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(team_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<CreateTeamMemberRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersWrite);
    // Capture audit fields before req is moved into the service call.
    let target_user_id = req.user_id;
    let role = req.role.to_string();
    let member = state
        .team_service
        .add_member(auth.user_id(), team_id, req, &grant_authz(&auth))
        .await?;
    let audit = TeamMemberAddedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        team_id,
        target_user_id,
        role,
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, "teams: failed to write team member added audit log");
    }
    let response = TeamMemberResponse::from_team_member(member).map_err(Problem::from)?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// One member of a team, as listed.
#[utoipa::path(
    tag = "Teams",
    get,
    path = "/teams/{team_id}/members/{user_id}",
    operation_id = "get_team_member",
    params(("team_id" = i32, Path), ("user_id" = i32, Path)),
    responses(
        (status = 200, description = "The membership", body = TeamMemberResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "The user is not a member of the team"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_team_member(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path((team_id, user_id)): Path<(i32, i32)>,
) -> Result<Json<TeamMemberResponse>, Problem> {
    permission_guard!(auth, UsersRead);
    let member = state.team_service.get_member(team_id, user_id).await?;
    Ok(Json(
        TeamMemberResponse::from_team_member(member).map_err(Problem::from)?,
    ))
}

#[utoipa::path(
    tag = "Teams",
    patch,
    path = "/teams/{team_id}/members/{user_id}",
    params(("team_id" = i32, Path), ("user_id" = i32, Path)),
    request_body = UpdateMemberRoleRequest,
    responses(
        (status = 200, description = "Updated membership", body = TeamMemberResponse),
        (status = 400, description = "The team holds a project's direct access; only an instance administrator changes its members here (others use /projects/{project_id}/access/users)"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Member not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_team_member_role(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path((team_id, user_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<UpdateMemberRoleRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersWrite);

    // Capture the audit field before req is moved into the service call.
    let audit_role = req.role.to_string();

    let member = state
        .team_service
        .set_member_role(team_id, user_id, req, &grant_authz(&auth))
        .await?;

    let audit = TeamMemberRoleUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        team_id,
        target_user_id: user_id,
        role: audit_role,
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, "teams: failed to write team member role update audit log");
    }

    let response = TeamMemberResponse::from_team_member(member).map_err(Problem::from)?;
    Ok(Json(response))
}

#[utoipa::path(
    tag = "Teams",
    delete,
    path = "/teams/{team_id}/members/{user_id}",
    params(("team_id" = i32, Path), ("user_id" = i32, Path)),
    responses(
        (status = 204, description = "Member removed"),
        (status = 400, description = "The team holds a project's direct access; only an instance administrator changes its members here (others use /projects/{project_id}/access/users)"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Member not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_team_member(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path((team_id, user_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, UsersWrite);
    state
        .team_service
        .remove_member(team_id, user_id, &grant_authz(&auth))
        .await?;
    let audit = TeamMemberRemovedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        team_id,
        target_user_id: user_id,
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        tracing::error!(error = %e, "teams: failed to write team member removed audit log");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    tag = "Teams",
    get,
    path = "/teams/{team_id}/projects",
    params(("team_id" = i32, Path)),
    responses(
        (status = 200, description = "Projects this team has access to", body = [ProjectAccessResponse]),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Team not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_team_projects(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<TeamsAppState>>,
    Path(team_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    // `UsersRead`, not `ProjectsRead`, to match the rest of this crate.
    // `ProjectsRead` is held by `Role::User` and `Role::Reader`, and team
    // ids are small sequential integers — guarding on it would let any
    // low-privilege account walk the whole access-control matrix (which
    // project is gated, to which team, at what role), defeating the
    // project-list filtering this feature exists to provide.
    permission_guard!(auth, UsersRead);
    let grants = state.team_service.list_team_projects(team_id).await?;
    let responses: Result<Vec<_>, _> = grants
        .into_iter()
        .map(ProjectAccessResponse::from_model)
        .collect();
    Ok(Json(responses.map_err(Problem::from)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checker::TeamProjectAccessChecker;
    use crate::service::DefaultTeamService;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::{team_members, users};
    use tower::ServiceExt;

    struct NoAudit;

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for NoAudit {
        async fn create_audit_log(
            &self,
            _operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    struct AllowSensitive;

    #[async_trait::async_trait]
    impl temps_core::SensitiveActionAuthorizer for AllowSensitive {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<
            temps_core::SensitiveActionDecision,
            temps_core::SensitiveActionAuthorizationError,
        > {
            Ok(temps_core::SensitiveActionDecision::Allow)
        }
    }

    fn state(db: MockDatabase) -> Arc<TeamsAppState> {
        let db = Arc::new(db.into_connection());
        Arc::new(TeamsAppState::new(
            Arc::new(DefaultTeamService::new(db.clone())),
            Arc::new(NoAudit),
            Arc::new(TeamProjectAccessChecker::new(db.clone())),
            Arc::new(AllowSensitive),
            Arc::new(crate::direct_access::ProjectDirectAccessService::new(
                db.clone(),
                Arc::new(TeamProjectAccessChecker::new(db)),
            )),
        ))
    }

    fn user(id: i32) -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id,
            name: "Member".to_string(),
            email: format!("member{id}@example.test"),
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

    fn membership(team_id: i32, user_id: i32) -> team_members::Model {
        let now = chrono::Utc::now();
        team_members::Model {
            id: 3,
            team_id,
            user_id,
            role: "viewer".to_string(),
            added_by: 1,
            created_at: now,
            updated_at: now,
        }
    }

    async fn get(
        state: Arc<TeamsAppState>,
        auth: Option<temps_auth::AuthContext>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = axum::http::Request::builder()
            .uri("/teams/1/members/5")
            .body(axum::body::Body::empty())
            .expect("request");
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = router()
            .with_state(state)
            .oneshot(request)
            .await
            .expect("router answers");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn reading_one_member_needs_a_token_and_users_read() {
        let empty = || state(MockDatabase::new(DatabaseBackend::Postgres));
        assert_eq!(get(empty(), None).await.0, StatusCode::UNAUTHORIZED);
        let no_users_read = temps_auth::AuthContext::new_session(user(1), Role::MetricsIngest);
        assert_eq!(
            get(empty(), Some(no_users_read)).await.0,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn one_member_reads_back_or_is_a_404_naming_it() {
        let found = state(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![membership(1, 5)]])
                .append_query_results([vec![user(5)]]),
        );
        let admin = || Some(temps_auth::AuthContext::new_session(user(1), Role::Admin));
        let (status, body) = get(found, admin()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["user_id"], 5);
        assert_eq!(body["team_id"], 1);
        assert_eq!(body["user_email"], "member5@example.test");

        let missing = state(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<team_members::Model>::new()]),
        );
        let (status, body) = get(missing, admin()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains('5') && detail.contains('1'), "{detail}");
    }
}
