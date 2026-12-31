// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET`/`PUT /projects/{id}/container-security`: which Linux capabilities
//! a project's containers get back after `cap_drop: ALL`.
//!
//! Changing it is held to the bar of the other host-hardening exceptions
//! (Compose security policies): `projects:write` on the project, an instance
//! administrator, recent MFA when the administrator enrolled it, and, for
//! the assistant, the owner's own confirmation of that exact card. Every
//! change is audited with the old and new value.
//!
//! `PUT /projects/{id}/container-security/read-only-root`: whether those
//! containers run with a read-only root filesystem. A writable one is the
//! default every project may have, so `projects:write` is enough. The
//! assistant needs the owner's confirmation to loosen it.
//!
//! `PUT /projects/{id}/container-security/refuse-root-images`: whether a
//! deployment of an image that runs as root is refused, under the same rules.

use axum::{
    extract::{Extension, Path, State},
    routing::{get, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{
    project_permission_guard, project_scope_guard, require_sensitive_action, RequireAuth,
};
use temps_core::{
    problemdetails::Problem, AuditLogger, AuditOperation, RequestMetadata, SensitiveAction,
    SensitiveActionAuthorizer,
};
use temps_workload::{ContainerCapability, ReadOnlyRoot};
use utoipa::ToSchema;

use crate::services::container_security::{
    adds_capabilities, ContainerSecurity, ContainerSecurityService,
};

/// State for the container security routes. Kept separate from the
/// projects `AppState` so they depend only on what they use.
pub struct ContainerSecurityAppState {
    pub container_security_service: Arc<ContainerSecurityService>,
    pub audit_service: Arc<dyn AuditLogger>,
    /// Team-based project access; `None` in the plain OSS binary.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// MFA step-up policy for widening the setting.
    pub sensitive_action_authorizer: Arc<dyn SensitiveActionAuthorizer>,
}

pub fn configure_container_security_routes() -> Router<Arc<ContainerSecurityAppState>> {
    Router::new()
        .route(
            "/projects/{id}/container-security",
            get(get_container_security).put(update_container_security),
        )
        .route(
            "/projects/{id}/container-security/read-only-root",
            put(update_read_only_root),
        )
        .route(
            "/projects/{id}/container-security/refuse-root-images",
            put(update_refuse_root_images),
        )
}

/// The operation id of the update, as the assistant's allowlists name it.
pub const UPDATE_CONTAINER_SECURITY_OPERATION: &str = "update_container_security";
/// The same for the read-only root filesystem.
pub const UPDATE_READ_ONLY_ROOT_OPERATION: &str = "update_read_only_root";
/// The same for refusing images that run as root.
pub const UPDATE_REFUSE_ROOT_IMAGES_OPERATION: &str = "update_refuse_root_images";

/// One capability a project may allow, explained for the console.
#[derive(Debug, Serialize, ToSchema)]
pub struct ContainerCapabilityOption {
    pub id: ContainerCapability,
    /// Short label, e.g. "Bind ports below 1024".
    pub label: &'static str,
    /// What allowing it does, in plain words.
    pub description: &'static str,
    /// What it costs in isolation.
    pub trade_off: &'static str,
}

impl ContainerCapabilityOption {
    pub fn catalog() -> Vec<Self> {
        ContainerCapability::ALL
            .iter()
            .map(|capability| match capability {
                ContainerCapability::NetBindService => Self {
                    id: *capability,
                    label: "Allow binding ports below 1024 (NET_BIND_SERVICE)",
                    description: "Lets an image whose entrypoint was marked with `setcap cap_net_bind_service=+ep` start, so it can listen on port 80 or 443 as a non-root user. Every other capability stays dropped and no-new-privileges stays on.",
                    trade_off: "A process in the container may listen on privileged ports inside its own network namespace. It cannot gain other capabilities or reach the host.",
                },
            })
            .collect()
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ContainerSecurityResponse {
    /// Capabilities this project's containers get back after `cap_drop:
    /// ALL`. Empty: fully hardened (the default). Applies from the next
    /// deployment.
    pub allowed_capabilities: Vec<ContainerCapability>,
    /// Every capability a project may allow. Nothing outside this list can
    /// be granted.
    pub options: Vec<ContainerCapabilityOption>,
    /// Hardening every project container keeps whatever is allowed.
    pub always_enforced: Vec<&'static str>,
    /// Whether the caller may change the allowed capabilities.
    pub can_edit: bool,
    /// Who may change them, for a caller who cannot.
    pub edit_requirement: &'static str,
    /// `null` (the default): this project's containers can write to their
    /// root filesystem. A list: it is read-only, except for these folders,
    /// `always_writable` and the volumes of the project. Applies from the
    /// next deployment, and to `job` crons from their next run.
    pub read_only_root_paths: Option<Vec<String>>,
    /// Folders a read-only root filesystem always leaves writable.
    pub always_writable: Vec<&'static str>,
    /// Whether the caller may change the read-only root filesystem and
    /// `refuse_root_images`.
    pub can_edit_read_only_root: bool,
    /// `false` (the default): an image that runs as root is deployed with a
    /// warning. `true`: its deployment fails before a container starts from
    /// it, and so does that of an image whose user cannot be told. Applies
    /// from the next deployment, and not to Compose services.
    pub refuse_root_images: bool,
}

const ALWAYS_ENFORCED: &[&str] = &[
    "Every Linux capability not allowed here is dropped",
    "no-new-privileges: setuid binaries and file capabilities never raise privileges",
    "A 512-process limit",
    "An init process for signals and zombie reaping",
];

const EDIT_REQUIREMENT: &str =
    "An instance administrator with projects:write on this project can change container security.";

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateContainerSecurityRequest {
    /// The capabilities to allow, as Docker names (`NET_BIND_SERVICE`).
    /// Anything outside `options` is rejected with 400.
    pub allowed_capabilities: Vec<String>,
    /// The value the editor loaded; the save fails with 409 if it changed.
    pub expected_allowed_capabilities: Vec<String>,
    /// Required (true) when the change allows a capability that was not
    /// allowed before.
    #[serde(default)]
    pub acknowledge_risks: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateReadOnlyRootRequest {
    /// `null`: containers can write to their root filesystem. A list
    /// (possibly empty): it is read-only except for these folders, named
    /// with their full path, and `/tmp`. Each is an in-memory folder that
    /// starts empty and is gone when the container stops.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schema(required, example = json!(["/var/cache/nginx", "/run"]))]
    pub writable_paths: Option<Vec<String>>,
    /// The value the editor loaded; the save fails with 409 if it changed.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schema(required)]
    pub expected_writable_paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRefuseRootImagesRequest {
    /// Whether a deployment of an image that runs as root fails.
    pub refuse_root_images: bool,
}

fn response(
    saved: ContainerSecurity,
    auth: &temps_auth::AuthContext,
    can_write: bool,
) -> ContainerSecurityResponse {
    ContainerSecurityResponse {
        allowed_capabilities: saved.allowed_capabilities,
        options: ContainerCapabilityOption::catalog(),
        always_enforced: ALWAYS_ENFORCED.to_vec(),
        can_edit: can_edit(auth),
        edit_requirement: EDIT_REQUIREMENT,
        read_only_root_paths: saved.read_only_root.map(Vec::from),
        always_writable: vec![ReadOnlyRoot::ALWAYS_WRITABLE],
        can_edit_read_only_root: can_write,
        refuse_root_images: saved.refuse_root_images,
    }
}

/// What every update asks first, so that the flag a reader gets and the answer
/// to a save cannot differ.
async fn require_project_write(
    state: &ContainerSecurityAppState,
    auth: &temps_auth::AuthContext,
    id: i32,
) -> Result<(), Problem> {
    project_permission_guard!(auth, ProjectsWrite, id, state.project_access_checker);
    project_scope_guard!(auth, id);
    Ok(())
}

/// Whether the containers could write where they cannot now. `from` is the
/// value the caller loaded, which the save compares with the stored one.
fn loosens_read_only_root(from: Option<&[String]>, to: Option<&[String]>) -> bool {
    match (from, to) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(from), Some(to)) => to.iter().any(|path| !from.contains(path)),
    }
}

fn can_edit(auth: &temps_auth::AuthContext) -> bool {
    auth.is_admin() && auth.has_permission(&temps_auth::Permission::ProjectsWrite)
}

fn require_admin(auth: &temps_auth::AuthContext) -> Result<(), Problem> {
    if !auth.is_admin() {
        return Err(temps_core::problemdetails::new(http::StatusCode::FORBIDDEN)
            .with_title("Instance administrator required")
            .with_detail(EDIT_REQUIREMENT));
    }
    Ok(())
}

#[utoipa::path(get, path = "/projects/{id}/container-security", tag = "Projects",
    params(("id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, body = ContainerSecurityResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = [])))]
pub async fn get_container_security(
    State(state): State<Arc<ContainerSecurityAppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<ContainerSecurityResponse>, Problem> {
    project_permission_guard!(auth, ProjectsRead, id, state.project_access_checker);
    project_scope_guard!(auth, id);
    let saved = state.container_security_service.get(id).await?;
    let can_write = require_project_write(&state, &auth, id).await.is_ok();
    Ok(Json(response(saved, &auth, can_write)))
}

#[utoipa::path(put, path = "/projects/{id}/container-security", tag = "Projects",
    params(("id" = i32, Path, description = "Project ID")),
    request_body = UpdateContainerSecurityRequest,
    responses(
        (status = 200, body = ContainerSecurityResponse),
        (status = 400, description = "A capability outside the allow-list, or a missing acknowledgement"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Instance administrator required, or the assistant tried to allow a capability without the owner's confirmation"),
        (status = 404, description = "Project not found"),
        (status = 409, description = "The setting changed since it was loaded; refresh before retrying"),
        (status = 428, description = "Recent MFA verification required"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = [])))]
pub async fn update_container_security(
    State(state): State<Arc<ContainerSecurityAppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    confirmation: Option<Extension<temps_core::ai_tool_call::ConfirmedAiWrite>>,
    Json(request): Json<UpdateContainerSecurityRequest>,
) -> Result<Json<ContainerSecurityResponse>, Problem> {
    require_project_write(&state, &auth, id).await?;
    require_admin(&auth)?;
    // Widening is the sensitive direction; narrowing back to fully hardened
    // is never challenged, so a person can always undo it quickly.
    let widens = adds_capabilities(
        id,
        &request.allowed_capabilities,
        &request.expected_allowed_capabilities,
    )?;
    if widens {
        temps_core::ai_tool_call::require_human_confirmation(
            ai_call.as_ref().map(|m| &m.0),
            confirmation.as_ref().map(|m| &m.0),
            UPDATE_CONTAINER_SECURITY_OPERATION,
        )?;
        require_sensitive_action(
            state.sensitive_action_authorizer.as_ref(),
            &auth,
            SensitiveAction::AllowContainerCapabilities { project_id: id },
        )
        .await?;
    }
    let change = state
        .container_security_service
        .update_allowed_capabilities(
            id,
            &request.allowed_capabilities,
            &request.expected_allowed_capabilities,
            request.acknowledge_risks,
        )
        .await?;
    if change.previous != change.current {
        let event = ContainerSecurityAudit {
            project_id: id,
            actor: auth.user_id(),
            ip_address: metadata.ip_address.to_string(),
            user_agent: metadata.user_agent,
            previous: change.previous.clone(),
            allowed_capabilities: change.current.clone(),
            acknowledged_risks: request.acknowledge_risks,
        };
        if let Err(error) = state.audit_service.create_audit_log(&event).await {
            tracing::error!(project_id = id, actor = auth.user_id(), %error, "Failed to record container security audit event");
        }
        tracing::info!(
            project_id = id,
            actor = auth.user_id(),
            previous = ?change.previous,
            allowed_capabilities = ?change.current,
            "Project container security changed; applies from the next deployment"
        );
    }
    let saved = state.container_security_service.get(id).await?;
    Ok(Json(response(saved, &auth, true)))
}

#[utoipa::path(put, path = "/projects/{id}/container-security/read-only-root", tag = "Projects",
    params(("id" = i32, Path, description = "Project ID")),
    request_body = UpdateReadOnlyRootRequest,
    responses(
        (status = 200, body = ContainerSecurityResponse),
        (status = 400, description = "A folder that cannot be made writable"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden, or the assistant tried to loosen the setting without the owner's confirmation"),
        (status = 404, description = "Project not found"),
        (status = 409, description = "The setting changed since it was loaded; refresh before retrying"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = [])))]
pub async fn update_read_only_root(
    State(state): State<Arc<ContainerSecurityAppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    confirmation: Option<Extension<temps_core::ai_tool_call::ConfirmedAiWrite>>,
    Json(request): Json<UpdateReadOnlyRootRequest>,
) -> Result<Json<ContainerSecurityResponse>, Problem> {
    require_project_write(&state, &auth, id).await?;
    if loosens_read_only_root(
        request.expected_writable_paths.as_deref(),
        request.writable_paths.as_deref(),
    ) {
        temps_core::ai_tool_call::require_human_confirmation(
            ai_call.as_ref().map(|m| &m.0),
            confirmation.as_ref().map(|m| &m.0),
            UPDATE_READ_ONLY_ROOT_OPERATION,
        )?;
    }
    let change = state
        .container_security_service
        .update_read_only_root(
            id,
            request.writable_paths.as_deref(),
            request.expected_writable_paths.as_deref(),
        )
        .await?;
    if change.previous != change.current {
        let event = ReadOnlyRootAudit {
            project_id: id,
            actor: auth.user_id(),
            ip_address: metadata.ip_address.to_string(),
            user_agent: metadata.user_agent,
            previous: change.previous.map(Vec::from),
            writable_paths: change.current.map(Vec::from),
        };
        if let Err(error) = state.audit_service.create_audit_log(&event).await {
            tracing::error!(project_id = id, actor = auth.user_id(), %error, "Failed to record read-only root filesystem audit event");
        }
        tracing::info!(
            project_id = id,
            actor = auth.user_id(),
            previous = ?event.previous,
            writable_paths = ?event.writable_paths,
            "Project read-only root filesystem changed; applies from the next deployment"
        );
    }
    let saved = state.container_security_service.get(id).await?;
    Ok(Json(response(saved, &auth, true)))
}

#[utoipa::path(put, path = "/projects/{id}/container-security/refuse-root-images", tag = "Projects",
    params(("id" = i32, Path, description = "Project ID")),
    request_body = UpdateRefuseRootImagesRequest,
    responses(
        (status = 200, body = ContainerSecurityResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden, or the assistant tried to accept such images again without the owner's confirmation"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = [])))]
pub async fn update_refuse_root_images(
    State(state): State<Arc<ContainerSecurityAppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    confirmation: Option<Extension<temps_core::ai_tool_call::ConfirmedAiWrite>>,
    Json(request): Json<UpdateRefuseRootImagesRequest>,
) -> Result<Json<ContainerSecurityResponse>, Problem> {
    require_project_write(&state, &auth, id).await?;
    if !request.refuse_root_images {
        temps_core::ai_tool_call::require_human_confirmation(
            ai_call.as_ref().map(|m| &m.0),
            confirmation.as_ref().map(|m| &m.0),
            UPDATE_REFUSE_ROOT_IMAGES_OPERATION,
        )?;
    }
    let changed = state
        .container_security_service
        .update_refuse_root_images(id, request.refuse_root_images)
        .await?;
    if changed {
        let event = RefuseRootImagesAudit {
            project_id: id,
            actor: auth.user_id(),
            ip_address: metadata.ip_address.to_string(),
            user_agent: metadata.user_agent,
            previous: !request.refuse_root_images,
            refuse_root_images: request.refuse_root_images,
        };
        if let Err(error) = state.audit_service.create_audit_log(&event).await {
            tracing::error!(project_id = id, actor = auth.user_id(), %error, "Failed to record the audit event of refusing images that run as root");
        }
        tracing::info!(
            project_id = id,
            actor = auth.user_id(),
            refuse_root_images = request.refuse_root_images,
            "Whether the project refuses images that run as root changed; applies from the next deployment"
        );
    }
    // After the audit, so that a failed read cannot lose it. Also the 404 of a
    // project that does not exist, which nothing changed.
    let saved = state.container_security_service.get(id).await?;
    Ok(Json(response(saved, &auth, true)))
}

#[derive(Serialize)]
pub(crate) struct RefuseRootImagesAudit {
    pub(crate) project_id: i32,
    pub(crate) actor: i32,
    pub(crate) ip_address: String,
    pub(crate) user_agent: String,
    pub(crate) previous: bool,
    pub(crate) refuse_root_images: bool,
}

impl AuditOperation for RefuseRootImagesAudit {
    fn operation_type(&self) -> String {
        "project.refuse_root_images.updated".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.actor)
    }
    fn ip_address(&self) -> Option<String> {
        Some(self.ip_address.clone())
    }
    fn user_agent(&self) -> &str {
        &self.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// `None` is a writable root filesystem.
#[derive(Serialize)]
pub(crate) struct ReadOnlyRootAudit {
    pub(crate) project_id: i32,
    pub(crate) actor: i32,
    pub(crate) ip_address: String,
    pub(crate) user_agent: String,
    pub(crate) previous: Option<Vec<String>>,
    pub(crate) writable_paths: Option<Vec<String>>,
}

impl AuditOperation for ReadOnlyRootAudit {
    fn operation_type(&self) -> String {
        "project.read_only_root.updated".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.actor)
    }
    fn ip_address(&self) -> Option<String> {
        Some(self.ip_address.clone())
    }
    fn user_agent(&self) -> &str {
        &self.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[derive(Serialize)]
pub(crate) struct ContainerSecurityAudit {
    pub(crate) project_id: i32,
    pub(crate) actor: i32,
    pub(crate) ip_address: String,
    pub(crate) user_agent: String,
    pub(crate) previous: Vec<ContainerCapability>,
    pub(crate) allowed_capabilities: Vec<ContainerCapability>,
    pub(crate) acknowledged_risks: bool,
}

impl AuditOperation for ContainerSecurityAudit {
    fn operation_type(&self) -> String {
        "project.container_security.updated".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.actor)
    }
    fn ip_address(&self) -> Option<String> {
        Some(self.ip_address.clone())
    }
    fn user_agent(&self) -> &str {
        &self.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use temps_auth::{AuthContext, Permission, Role};
    use temps_core::{
        SensitiveActionAuthorizationError, SensitiveActionDecision, SensitiveActionPrincipal,
    };
    use tower::ServiceExt;

    const URI: &str = "/projects/7/container-security";

    #[derive(Default)]
    struct RecordingAudit(Mutex<Vec<(String, serde_json::Value)>>);

    #[temps_core::async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let body = serde_json::from_str(&operation.serialize()?).expect("audit body is JSON");
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((operation.operation_type(), body));
            Ok(())
        }
    }

    impl RecordingAudit {
        fn recorded(&self) -> Vec<(String, serde_json::Value)> {
            self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
        }
    }

    struct Policy(SensitiveActionDecision);

    #[temps_core::async_trait::async_trait]
    impl SensitiveActionAuthorizer for Policy {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(self.0.clone())
        }
    }

    fn allow() -> Policy {
        Policy(SensitiveActionDecision::Allow)
    }

    fn step_up() -> Policy {
        Policy(SensitiveActionDecision::RequireVerification {
            mfa_setup_required: false,
        })
    }

    fn stored(values: &[&str]) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([
            (
                "allowed_capabilities",
                Value::from(values.iter().map(|v| v.to_string()).collect::<Vec<_>>()),
            ),
            ("read_only_root_paths", Value::from(None::<Vec<String>>)),
            ("refuse_root_images", Value::from(false)),
        ])
    }

    /// The row as the update locks it: only the column it changes.
    fn locked_root(paths: Option<&[&str]>) -> BTreeMap<&'static str, Value> {
        let paths = paths.map(|paths| paths.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        BTreeMap::from([("read_only_root_paths", Value::from(paths))])
    }

    fn stored_root(paths: &[&str]) -> BTreeMap<&'static str, Value> {
        let mut row = stored(&[]);
        row.insert(
            "read_only_root_paths",
            Value::from(Some(
                paths.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            )),
        );
        row
    }

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 3,
            name: "Test admin".into(),
            email: "admin@example.test".into(),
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn admin() -> AuthContext {
        AuthContext::new_persisted_session(user(), Role::Admin, 42)
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "198.51.100.7".to_string(),
            user_agent: "container-security-test".to_string(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://temps.example.test".to_string(),
            scheme: "https".to_string(),
            host: "temps.example.test".to_string(),
            is_secure: true,
        }
    }

    struct Harness {
        router: Router,
        audit: Arc<RecordingAudit>,
    }

    fn harness(db: MockDatabase, policy: Policy) -> Harness {
        harness_with(db, policy, None)
    }

    fn harness_with(
        db: MockDatabase,
        policy: Policy,
        project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    ) -> Harness {
        let audit = Arc::new(RecordingAudit::default());
        let state = Arc::new(ContainerSecurityAppState {
            container_security_service: Arc::new(ContainerSecurityService::new(Arc::new(
                db.into_connection(),
            ))),
            audit_service: audit.clone(),
            project_access_checker,
            sensitive_action_authorizer: Arc::new(policy),
        });
        Harness {
            router: configure_container_security_routes().with_state(state),
            audit,
        }
    }

    fn empty_db() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
    }

    /// A database holding `before` that accepts one save, and then `after`.
    fn saving_db(before: &[&str], after: &[&str]) -> MockDatabase {
        saving_rows(stored(before), stored(after))
    }

    fn saving_rows(
        before: BTreeMap<&'static str, Value>,
        after: BTreeMap<&'static str, Value>,
    ) -> MockDatabase {
        empty_db()
            .append_query_results([vec![before], vec![after]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
    }

    struct Call {
        uri: &'static str,
        method: &'static str,
        body: Option<serde_json::Value>,
        auth: Option<AuthContext>,
        ai: bool,
    }

    async fn send(router: Router, call: Call) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder().method(call.method).uri(call.uri);
        if call.body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let mut request = request
            .body(
                call.body
                    .map_or_else(Body::empty, |b| Body::from(b.to_string())),
            )
            .expect("request");
        request.extensions_mut().insert(metadata());
        if let Some(auth) = call.auth {
            request.extensions_mut().insert(auth);
        }
        if call.ai {
            request
                .extensions_mut()
                .insert(temps_core::ai_tool_call::AiToolCall);
        }
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    fn put(body: serde_json::Value, auth: AuthContext) -> Call {
        Call {
            uri: URI,
            method: "PUT",
            body: Some(body),
            auth: Some(auth),
            ai: false,
        }
    }

    fn allow_nbs() -> serde_json::Value {
        serde_json::json!({
            "allowed_capabilities": ["NET_BIND_SERVICE"],
            "expected_allowed_capabilities": [],
            "acknowledge_risks": true
        })
    }

    #[tokio::test]
    async fn both_routes_require_authentication() {
        for (method, body) in [("GET", None), ("PUT", Some(allow_nbs()))] {
            let h = harness(empty_db(), allow());
            let call = Call {
                uri: URI,
                method,
                body,
                auth: None,
                ai: false,
            };
            assert_eq!(
                send(h.router, call).await.0,
                StatusCode::UNAUTHORIZED,
                "{method}"
            );
        }
    }

    /// A project role that can only read, whatever the instance role allows.
    struct ProjectViewer;

    #[temps_core::async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for ProjectViewer {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(true)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Some(vec![Permission::ProjectsRead.to_string()]))
        }
    }

    /// The console offers the form by this flag, so it must be the answer a
    /// save would get.
    #[tokio::test]
    async fn a_member_who_can_only_read_the_project_is_not_offered_the_form() {
        let writer = AuthContext::new_persisted_session(user(), Role::User, 42);
        let viewer: Option<Arc<dyn temps_core::ProjectAccessChecker>> =
            Some(Arc::new(ProjectViewer));
        for (checker, can_edit) in [(None, true), (viewer, false)] {
            let db = empty_db().append_query_results([vec![stored(&[])]]);
            let h = harness_with(db, allow(), checker.clone());
            let read = Call {
                uri: URI,
                method: "GET",
                body: None,
                auth: Some(writer.clone()),
                ai: false,
            };
            let (status, body) = send(h.router, read).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["can_edit_read_only_root"], can_edit);
            if can_edit {
                continue;
            }
            let save = Call {
                uri: "/projects/7/container-security/read-only-root",
                method: "PUT",
                body: Some(serde_json::json!({
                    "writable_paths": [],
                    "expected_writable_paths": null,
                })),
                auth: Some(writer.clone()),
                ai: false,
            };
            let h = harness_with(empty_db(), allow(), checker);
            let (status, body) = send(h.router, save).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        }
    }

    /// Turning it on needs nobody; giving a place to write back does.
    #[tokio::test]
    async fn the_assistant_loosens_a_read_only_root_only_when_its_owner_confirms() {
        let ask = |to: serde_json::Value, from: serde_json::Value| Call {
            uri: "/projects/7/container-security/read-only-root",
            method: "PUT",
            body: Some(serde_json::json!({
                "writable_paths": to,
                "expected_writable_paths": from,
            })),
            auth: Some(admin()),
            ai: true,
        };
        let on = serde_json::json!(["/run"]);
        for looser in [serde_json::Value::Null, serde_json::json!(["/run", "/srv"])] {
            let h = harness(empty_db(), allow());
            let (status, body) = send(h.router, ask(looser, on.clone())).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(h.audit.recorded().is_empty());
        }
        for (to, from, before, after) in [
            (
                on.clone(),
                serde_json::Value::Null,
                locked_root(None),
                stored_root(&["/run"]),
            ),
            (
                serde_json::json!([]),
                on.clone(),
                locked_root(Some(&["/run"])),
                stored_root(&[]),
            ),
        ] {
            let h = harness(saving_rows(before, after), allow());
            let (status, body) = send(h.router, ask(to, from)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }

    #[tokio::test]
    async fn a_reader_sees_the_setting_and_who_may_change_it() {
        let h = harness(
            empty_db().append_query_results([vec![stored(&["NET_BIND_SERVICE"])]]),
            allow(),
        );
        let call = Call {
            uri: URI,
            method: "GET",
            body: None,
            auth: Some(AuthContext::new_session(user(), Role::Reader)),
            ai: false,
        };
        let (status, body) = send(h.router, call).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["allowed_capabilities"],
            serde_json::json!(["NET_BIND_SERVICE"])
        );
        assert_eq!(body["can_edit"], false);
        assert_eq!(body["edit_requirement"], EDIT_REQUIREMENT);
        assert_eq!(body["options"][0]["id"], "NET_BIND_SERVICE");
        assert_eq!(
            body["always_enforced"].as_array().map(Vec::len),
            Some(ALWAYS_ENFORCED.len())
        );
    }

    #[tokio::test]
    async fn an_admin_reading_a_missing_project_gets_404() {
        let h = harness(
            empty_db().append_query_results([Vec::<BTreeMap<&str, Value>>::new()]),
            allow(),
        );
        let call = Call {
            uri: URI,
            method: "GET",
            body: None,
            auth: Some(admin()),
            ai: false,
        };
        let (status, body) = send(h.router, call).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("Project 7"));
    }

    #[tokio::test]
    async fn only_an_instance_administrator_with_projects_write_may_change_it() {
        let read_only_key = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsRead]),
            "read only".into(),
            1,
        );
        let restricted_writer = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsWrite]),
            "project writer".into(),
            1,
        );
        let token = AuthContext::new_deployment_token(7, None, None, 1, "ci".into(), vec![]);
        for (label, auth) in [
            ("user session", AuthContext::new_session(user(), Role::User)),
            (
                "reader session",
                AuthContext::new_session(user(), Role::Reader),
            ),
            ("read-only key", read_only_key),
            ("restricted writer key", restricted_writer),
            ("deployment token", token),
        ] {
            let h = harness(empty_db(), allow());
            let (status, _) = send(h.router, put(allow_nbs(), auth)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{label}");
            assert!(h.audit.recorded().is_empty(), "{label}");
        }
    }

    #[tokio::test]
    async fn an_admin_allowing_the_capability_saves_it_and_audits_old_and_new() {
        let h = harness(saving_db(&[], &["NET_BIND_SERVICE"]), allow());
        let (status, body) = send(h.router, put(allow_nbs(), admin())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["allowed_capabilities"],
            serde_json::json!(["NET_BIND_SERVICE"])
        );
        assert_eq!(body["can_edit"], true);

        let recorded = h.audit.recorded();
        assert_eq!(recorded.len(), 1);
        let (operation, event) = &recorded[0];
        assert_eq!(operation, "project.container_security.updated");
        assert_eq!(event["project_id"], 7);
        assert_eq!(event["actor"], 3);
        assert_eq!(event["previous"], serde_json::json!([]));
        assert_eq!(
            event["allowed_capabilities"],
            serde_json::json!(["NET_BIND_SERVICE"])
        );
        assert_eq!(event["acknowledged_risks"], true);
        assert_eq!(event["ip_address"], "198.51.100.7");
    }

    #[tokio::test]
    async fn an_unrestricted_admin_api_key_can_allow_it_too() {
        // The CLI authenticates with an API key; the policy decides whether
        // it needs step-up, the handler does not refuse it outright.
        let key = AuthContext::new_api_key(user(), Some(Role::Admin), None, "cli".into(), 5);
        let h = harness(saving_db(&[], &["NET_BIND_SERVICE"]), allow());
        let (status, body) = send(h.router, put(allow_nbs(), key)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(h.audit.recorded().len(), 1);
    }

    #[tokio::test]
    async fn arbitrary_or_dangerous_capabilities_are_rejected_with_400() {
        for bad in [
            "SYS_ADMIN",
            "ALL",
            "privileged",
            "NET_RAW",
            "TOTALLY_MADE_UP",
        ] {
            let h = harness(empty_db(), allow());
            let body = serde_json::json!({
                "allowed_capabilities": [bad],
                "expected_allowed_capabilities": [],
                "acknowledge_risks": true
            });
            let (status, problem) = send(h.router, put(body, admin())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert!(
                problem["detail"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("only NET_BIND_SERVICE"),
                "{bad}: {problem}"
            );
            assert!(h.audit.recorded().is_empty());
        }
    }

    #[tokio::test]
    async fn extra_fields_are_rejected() {
        let h = harness(empty_db(), allow());
        let body = serde_json::json!({
            "allowed_capabilities": [],
            "expected_allowed_capabilities": [],
            "privileged": true
        });
        let (status, _) = send(h.router, put(body, admin())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn adding_without_acknowledgement_is_a_400_and_writes_nothing() {
        let h = harness(
            empty_db().append_query_results([vec![stored(&[])]]),
            allow(),
        );
        let body = serde_json::json!({
            "allowed_capabilities": ["NET_BIND_SERVICE"],
            "expected_allowed_capabilities": []
        });
        let (status, problem) = send(h.router, put(body, admin())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(problem["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("acknowledge_risks"));
        assert!(h.audit.recorded().is_empty());
    }

    #[tokio::test]
    async fn a_stale_editor_gets_409_and_nothing_is_audited() {
        let h = harness(
            empty_db().append_query_results([vec![stored(&["NET_BIND_SERVICE"])]]),
            allow(),
        );
        let body = serde_json::json!({
            "allowed_capabilities": [],
            "expected_allowed_capabilities": [],
        });
        let (status, _) = send(h.router, put(body, admin())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(h.audit.recorded().is_empty());
    }

    #[tokio::test]
    async fn widening_needs_recent_mfa_but_narrowing_never_does() {
        // Widening is challenged before the database is touched.
        let h = harness(empty_db(), step_up());
        let (status, _) = send(h.router, put(allow_nbs(), admin())).await;
        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
        assert!(h.audit.recorded().is_empty());

        // Going back to fully hardened is never blocked by step-up.
        let h = harness(saving_db(&["NET_BIND_SERVICE"], &[]), step_up());
        let body = serde_json::json!({
            "allowed_capabilities": [],
            "expected_allowed_capabilities": ["NET_BIND_SERVICE"],
        });
        let (status, body) = send(h.router, put(body, admin())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allowed_capabilities"], serde_json::json!([]));
        assert_eq!(
            h.audit.recorded()[0].1["previous"],
            serde_json::json!(["NET_BIND_SERVICE"])
        );
    }

    #[tokio::test]
    async fn the_assistant_cannot_widen_it_without_the_owners_confirmation() {
        let h = harness(empty_db(), allow());
        let mut call = put(allow_nbs(), admin());
        call.ai = true;
        let (status, _) = send(h.router, call).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(h.audit.recorded().is_empty());
    }

    #[tokio::test]
    async fn an_unchanged_save_is_not_audited() {
        let h = harness(
            empty_db().append_query_results([
                vec![stored(&["NET_BIND_SERVICE"])],
                vec![stored(&["NET_BIND_SERVICE"])],
            ]),
            allow(),
        );
        let body = serde_json::json!({
            "allowed_capabilities": ["NET_BIND_SERVICE"],
            "expected_allowed_capabilities": ["NET_BIND_SERVICE"],
        });
        let (status, _) = send(h.router, put(body, admin())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(h.audit.recorded().is_empty());
    }

    #[test]
    fn the_schemas_are_published() {
        use utoipa::OpenApi;
        let doc = serde_json::to_value(super::super::ApiDoc::openapi()).expect("openapi");
        let paths = &doc["paths"]["/projects/{id}/container-security"];
        assert!(paths["get"].is_object() && paths["put"].is_object());
        let schemas = &doc["components"]["schemas"];
        for name in [
            "ContainerSecurityResponse",
            "UpdateContainerSecurityRequest",
            "ContainerCapabilityOption",
            "ContainerCapability",
        ] {
            assert!(schemas[name].is_object(), "{name} missing");
        }
    }

    const ROOT_URI: &str = "/projects/7/container-security/read-only-root";

    fn put_root(body: serde_json::Value, auth: Option<AuthContext>) -> Call {
        Call {
            uri: ROOT_URI,
            method: "PUT",
            body: Some(body),
            auth,
            ai: false,
        }
    }

    fn turn_on() -> serde_json::Value {
        serde_json::json!({ "writable_paths": ["/data"], "expected_writable_paths": null })
    }

    /// It only takes away what the containers can do, so whoever edits the
    /// project may change it: no administrator and no recent MFA.
    #[tokio::test]
    async fn a_project_writer_turns_the_read_only_root_on_and_it_is_audited() {
        let h = harness(
            saving_rows(locked_root(None), stored_root(&["/data"])),
            step_up(),
        );
        let writer = AuthContext::new_persisted_session(user(), Role::User, 42);
        let (status, body) = send(h.router, put_root(turn_on(), Some(writer))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["read_only_root_paths"], serde_json::json!(["/data"]));
        assert_eq!(body["always_writable"], serde_json::json!(["/tmp"]));
        assert_eq!(body["can_edit_read_only_root"], true);
        assert_eq!(body["can_edit"], false);
        let audit = h.audit.recorded();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].0, "project.read_only_root.updated");
        assert_eq!(audit[0].1["previous"], serde_json::Value::Null);
        assert_eq!(audit[0].1["writable_paths"], serde_json::json!(["/data"]));
    }

    #[tokio::test]
    async fn the_read_only_root_is_refused_without_the_right_to_change_the_project() {
        let h = harness(empty_db(), allow());
        let (status, _) = send(h.router, put_root(turn_on(), None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let reader = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsRead]),
            "reader".into(),
            5,
        );
        let h = harness(empty_db(), allow());
        let (status, _) = send(h.router, put_root(turn_on(), Some(reader))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(h.audit.recorded().is_empty());
    }

    #[tokio::test]
    async fn a_bad_folder_an_omitted_value_and_a_stale_editor_change_nothing() {
        let h = harness(empty_db(), allow());
        let bad = serde_json::json!({
            "writable_paths": ["/proc"], "expected_writable_paths": null
        });
        let (status, body) = send(h.router, put_root(bad, Some(admin()))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("/proc"), "{body}");

        // Leaving a field out must not read as "writable".
        let h = harness(empty_db(), allow());
        let partial = serde_json::json!({ "writable_paths": [] });
        let (status, _) = send(h.router, put_root(partial, Some(admin()))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let h = harness(
            empty_db().append_query_results([vec![locked_root(Some(&["/x"]))]]),
            allow(),
        );
        let (status, _) = send(h.router, put_root(turn_on(), Some(admin()))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(h.audit.recorded().is_empty());
    }

    fn refuse_root(refuse: bool, auth: Option<AuthContext>, ai: bool) -> Call {
        Call {
            uri: "/projects/7/container-security/refuse-root-images",
            method: "PUT",
            body: Some(serde_json::json!({ "refuse_root_images": refuse })),
            auth,
            ai,
        }
    }

    /// A save that changes `rows` rows, read back as `refuse`.
    fn refusing_db(rows: u64, refuse: bool) -> MockDatabase {
        let mut row = stored(&[]);
        row.insert("refuse_root_images", Value::from(refuse));
        empty_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: rows,
            }])
            .append_query_results([vec![row]])
    }

    /// Like the read-only root: no administrator and no recent MFA.
    #[tokio::test]
    async fn a_project_writer_refuses_root_images_and_it_is_audited_once() {
        let writer = || AuthContext::new_persisted_session(user(), Role::User, 42);
        let h = harness(refusing_db(1, true), step_up());
        let (status, body) = send(h.router, refuse_root(true, Some(writer()), false)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["refuse_root_images"], true);
        let audit = h.audit.recorded();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].0, "project.refuse_root_images.updated");
        assert_eq!(audit[0].1["project_id"], 7);
        assert_eq!(audit[0].1["previous"], false);
        assert_eq!(audit[0].1["refuse_root_images"], true);

        // Already on: the answer is the same, and there is nothing to audit.
        let h = harness(refusing_db(0, true), step_up());
        let (status, _) = send(h.router, refuse_root(true, Some(writer()), false)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(h.audit.recorded().is_empty());
    }

    /// The change is saved, so it is audited even when reading it back fails.
    #[tokio::test]
    async fn a_saved_change_is_audited_when_reading_it_back_fails() {
        let db = empty_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())]);
        let h = harness(db, allow());
        let (status, body) = send(h.router, refuse_root(true, Some(admin()), false)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let audit = h.audit.recorded();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].1["refuse_root_images"], true);
    }

    #[tokio::test]
    async fn refusing_root_images_needs_the_right_to_change_the_project() {
        let reader = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsRead]),
            "reader".into(),
            5,
        );
        for (auth, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(reader), StatusCode::FORBIDDEN),
        ] {
            let h = harness(empty_db(), allow());
            let (status, _) = send(h.router, refuse_root(true, auth, false)).await;
            assert_eq!(status, expected);
            assert!(h.audit.recorded().is_empty());
        }
    }

    #[tokio::test]
    async fn refusing_root_images_for_a_missing_project_is_not_found() {
        let db = empty_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results([Vec::<BTreeMap<&'static str, Value>>::new()]);
        let h = harness(db, allow());
        let (status, body) = send(h.router, refuse_root(true, Some(admin()), false)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(h.audit.recorded().is_empty());
    }

    #[tokio::test]
    async fn the_assistant_accepts_root_images_again_only_when_its_owner_confirms() {
        assert!(temps_core::ai_tool_call::requires_human_consent(
            UPDATE_REFUSE_ROOT_IMAGES_OPERATION
        ));
        let h = harness(empty_db(), allow());
        let (status, body) = send(h.router, refuse_root(false, Some(admin()), true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(h.audit.recorded().is_empty());

        let h = harness(refusing_db(1, true), allow());
        let (status, body) = send(h.router, refuse_root(true, Some(admin()), true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}
