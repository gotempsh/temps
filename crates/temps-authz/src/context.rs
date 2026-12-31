// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub use super::api_key_scope::ApiKeyScope;
use super::permissions::{Permission, Role};
use super::plugin_delegation::PluginDelegation;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_entities::project_deployment_api_access::{
    DeploymentApiFeature, DEPLOYMENT_API_ACCESS_SETTING,
};
use temps_entities::users;
use utoipa::ToSchema;

/// The stored hash of the secret an agent key's request authenticated
/// with. A session start compares it with the key's row, under the row's
/// lock, so a request authenticated before a rotation cannot open a session
/// after it. Never serialized or printed.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentKeyCredential(String);

impl AgentKeyCredential {
    pub fn new(stored_hash: impl Into<String>) -> Self {
        Self(stored_hash.into())
    }

    /// Whether `stored_hash`, read from the key's row, is still the secret
    /// this request authenticated with.
    pub fn is_current(&self, stored_hash: &str) -> bool {
        self.0 == stored_hash
    }
}

impl std::fmt::Debug for AgentKeyCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AgentKeyCredential(***)")
    }
}

/// Info extracted from a deployment token auth source.
#[derive(Debug, Clone)]
pub struct DeploymentTokenInfo {
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub token_id: i32,
    pub token_name: String,
}

/// The deployment-token permission that satisfies `permission`, for the few
/// a deployment token can hold.
fn deployment_permission_for(permission: &Permission) -> Option<DeploymentTokenPermission> {
    use DeploymentTokenPermission as Token;
    match permission {
        Permission::AnalyticsRead => Some(Token::AnalyticsRead),
        Permission::AnalyticsWrite => Some(Token::VisitorsEnrich),
        Permission::EmailsSend => Some(Token::EmailsSend),
        Permission::AiGatewayExecute => Some(Token::AiGatewayExecute),
        Permission::FlagsRead => Some(Token::FlagsRead),
        Permission::BlobRead => Some(Token::BlobRead),
        Permission::BlobWrite => Some(Token::BlobWrite),
        Permission::BlobDelete => Some(Token::BlobDelete),
        Permission::KvRead => Some(Token::KvRead),
        Permission::KvWrite => Some(Token::KvWrite),
        Permission::KvDelete => Some(Token::KvDelete),
        _ => None,
    }
}

/// The standard permissions that stand behind a deployment-token permission.
///
/// This is the inverse of the mapping in [`AuthContext::has_permission`]: a
/// token holding `permission` can do what these standard permissions allow, so
/// whoever hands it out must hold all of them. `FullAccess` expands to every
/// other token permission. The dedicated OTLP ingest path checks
/// `EventsWrite` without granting access to general OTel management.
pub fn standard_permissions_behind(permission: &DeploymentTokenPermission) -> Vec<Permission> {
    use DeploymentTokenPermission as Token;
    match permission {
        Token::VisitorsEnrich => vec![Permission::AnalyticsWrite],
        Token::EmailsSend => vec![Permission::EmailsSend],
        Token::AnalyticsRead => vec![Permission::AnalyticsRead],
        Token::EventsWrite => vec![Permission::OtelWrite],
        Token::ErrorsRead => vec![Permission::ErrorTrackingRead],
        Token::AiGatewayExecute => vec![Permission::AiGatewayExecute],
        Token::FlagsRead => vec![Permission::FlagsRead],
        Token::BlobRead => vec![Permission::BlobRead],
        Token::BlobWrite => vec![Permission::BlobWrite],
        Token::BlobDelete => vec![Permission::BlobDelete],
        Token::KvRead => vec![Permission::KvRead],
        Token::KvWrite => vec![Permission::KvWrite],
        Token::KvDelete => vec![Permission::KvDelete],
        Token::SourceMapsWrite => vec![Permission::ErrorTrackingCreate],
        Token::FullAccess => Token::all()
            .iter()
            .filter(|each| **each != Token::FullAccess)
            .flat_map(standard_permissions_behind)
            .collect(),
    }
}

// Simplified user schema for OpenAPI documentation
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserSchema {
    pub id: i32,
    pub email: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AuthSource {
    Session {
        user: users::Model,
        /// Database identity of the authenticated browser session. Kept out
        /// of serialized contexts because it is an internal authorization
        /// handle, not API response data.
        #[serde(skip)]
        session_id: Option<i32>,
    },
    CliToken {
        user: users::Model,
    },
    ApiKey {
        user: users::Model,
        role: Option<Role>,                   // None for custom permissions
        permissions: Option<Vec<Permission>>, // Some for custom permissions
        key_name: String,
        key_id: i32,
        #[serde(default)]
        scope: Option<ApiKeyScope>,
        /// The vault bundle an agent key (`tkv_`) is confined to (ADR-132).
        /// Such a key reaches only the agent session API of that bundle.
        #[serde(default)]
        bundle_id: Option<String>,
        /// Which secret of an agent key authenticated this request, so a
        /// session start can refuse one a rotation replaced meanwhile.
        #[serde(skip)]
        credential: Option<AgentKeyCredential>,
        /// The address the key was presented from, so work that outlives the
        /// request can hold the key to its allowed networks again (ADR-137).
        /// `None` when it was not recorded, which a restricted key is
        /// refused for.
        #[serde(skip)]
        source_ip: Option<std::net::IpAddr>,
    },
    /// Deployment token for machine-to-machine API access
    /// Used by deployed applications to access Temps APIs
    DeploymentToken {
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        token_id: i32,
        token_name: String,
        permissions: Vec<DeploymentTokenPermission>,
    },
}

// Schema version for OpenAPI documentation
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub enum AuthSourceSchema {
    Session {
        user: UserSchema,
    },
    CliToken {
        user: UserSchema,
    },
    ApiKey {
        user: UserSchema,
        role: Option<Role>,
        permissions: Option<Vec<Permission>>,
        key_name: String,
        key_id: i32,
    },
    DeploymentToken {
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        token_id: i32,
        token_name: String,
        permissions: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthContext {
    /// User associated with this auth context (None for deployment tokens)
    pub user: Option<users::Model>,
    pub source: AuthSource,
    pub effective_role: Role,
    pub custom_permissions: Option<Vec<Permission>>, // Some for custom permissions
    /// Deployment token permissions (separate from user permissions)
    pub deployment_token_permissions: Option<Vec<DeploymentTokenPermission>>,
    /// Set when a plugin makes this call within a narrowed grant. Never
    /// serialized, and only [`AuthContext::delegated_to_plugin`] sets it.
    #[serde(skip)]
    delegation: Option<Arc<PluginDelegation>>,
}

// Schema version for OpenAPI documentation
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuthContextSchema {
    pub user: Option<UserSchema>,
    pub source: AuthSourceSchema,
    pub effective_role: Role,
    pub custom_permissions: Option<Vec<Permission>>,
    pub deployment_token_permissions: Option<Vec<String>>,
}

impl AuthContext {
    pub fn new_session(user: users::Model, role: Role) -> Self {
        Self {
            user: Some(user.clone()),
            source: AuthSource::Session {
                user,
                session_id: None,
            },
            effective_role: role,
            custom_permissions: None,
            deployment_token_permissions: None,
            delegation: None,
        }
    }

    /// Construct a browser-session context backed by a persisted session row.
    /// Production middleware uses this constructor so sensitive-action checks
    /// can scope elevation to this device. `new_session` remains convenient for
    /// unit tests that do not exercise session-bound policy.
    pub fn new_persisted_session(user: users::Model, role: Role, session_id: i32) -> Self {
        Self {
            user: Some(user.clone()),
            source: AuthSource::Session {
                user,
                session_id: Some(session_id),
            },
            effective_role: role,
            custom_permissions: None,
            deployment_token_permissions: None,
            delegation: None,
        }
    }

    pub fn new_cli_token(user: users::Model, role: Role) -> Self {
        Self {
            user: Some(user.clone()),
            source: AuthSource::CliToken { user },
            effective_role: role,
            custom_permissions: None,
            deployment_token_permissions: None,
            delegation: None,
        }
    }

    pub fn new_api_key(
        user: users::Model,
        role: Option<Role>,
        permissions: Option<Vec<Permission>>,
        key_name: String,
        key_id: i32,
    ) -> Self {
        Self {
            user: Some(user.clone()),
            source: AuthSource::ApiKey {
                user,
                role: role.clone(),
                permissions: permissions.clone(),
                key_name,
                key_id,
                scope: None,
                bundle_id: None,
                credential: None,
                source_ip: None,
            },
            effective_role: role.unwrap_or(Role::Custom),
            custom_permissions: permissions,
            deployment_token_permissions: None,
            delegation: None,
        }
    }

    /// The grant a plugin's call is confined to, when a plugin makes it.
    pub(crate) fn delegation(&self) -> Option<&Arc<PluginDelegation>> {
        self.delegation.as_ref()
    }

    /// A copy that can do only what `delegation` allows.
    pub(crate) fn without_own_authority(&self, delegation: Arc<PluginDelegation>) -> Self {
        let mut source = self.source.clone();
        match &mut source {
            AuthSource::Session { session_id, .. } => *session_id = None,
            AuthSource::ApiKey {
                role, permissions, ..
            } => {
                *role = None;
                *permissions = Some(Vec::new());
            }
            AuthSource::DeploymentToken { permissions, .. } => permissions.clear(),
            AuthSource::CliToken { .. } => {}
        }
        Self {
            user: self.user.clone(),
            source,
            effective_role: Role::Custom,
            custom_permissions: Some(Vec::new()),
            deployment_token_permissions: None,
            delegation: Some(delegation),
        }
    }

    pub fn with_api_key_scope(mut self, resource_scope: Option<ApiKeyScope>) -> Self {
        if let AuthSource::ApiKey { scope, .. } = &mut self.source {
            *scope = resource_scope;
        }
        self
    }

    /// Confines an API-key context to one vault bundle (an agent key).
    pub fn with_api_key_bundle(mut self, bundle: Option<String>) -> Self {
        if let AuthSource::ApiKey { bundle_id, .. } = &mut self.source {
            *bundle_id = bundle;
        }
        self
    }

    /// Records which secret of an agent key authenticated this request.
    pub fn with_agent_key_credential(mut self, presented: Option<AgentKeyCredential>) -> Self {
        if let AuthSource::ApiKey { credential, .. } = &mut self.source {
            *credential = presented;
        }
        self
    }

    /// Records the address an API key was presented from.
    pub fn with_api_key_source(mut self, source: Option<std::net::IpAddr>) -> Self {
        if let AuthSource::ApiKey { source_ip, .. } = &mut self.source {
            *source_ip = source;
        }
        self
    }

    /// The address this request's API key was presented from, when known.
    pub fn api_key_source(&self) -> Option<std::net::IpAddr> {
        match &self.source {
            AuthSource::ApiKey { source_ip, .. } => *source_ip,
            _ => None,
        }
    }

    /// The id of the API key behind this request, if one is.
    pub fn api_key_id(&self) -> Option<i32> {
        match &self.source {
            AuthSource::ApiKey { key_id, .. } => Some(*key_id),
            _ => None,
        }
    }

    /// Which secret of an agent key authenticated this request, when known.
    pub fn agent_key_credential(&self) -> Option<&AgentKeyCredential> {
        match &self.source {
            AuthSource::ApiKey { credential, .. } => credential.as_ref(),
            _ => None,
        }
    }

    /// The vault bundle an agent key is confined to, if this is one.
    pub fn api_key_bundle(&self) -> Option<&str> {
        match &self.source {
            AuthSource::ApiKey { bundle_id, .. } => bundle_id.as_deref(),
            _ => None,
        }
    }

    /// The key ID and bundle of an agent key (`tkv_`), if this is one.
    pub fn agent_key(&self) -> Option<(i32, &str)> {
        match &self.source {
            AuthSource::ApiKey {
                key_id,
                bundle_id: Some(bundle_id),
                ..
            } => Some((*key_id, bundle_id.as_str())),
            _ => None,
        }
    }

    pub fn api_key_scope(&self) -> Option<&ApiKeyScope> {
        match &self.source {
            AuthSource::ApiKey { scope, .. } => scope.as_ref(),
            _ => None,
        }
    }

    /// The only environment an API key may see, when it is scoped to one.
    ///
    /// `project_scope_guard!` proves the project and nothing narrower. A
    /// handler listed in `ENVIRONMENT_READ_ROUTES` therefore passes this to
    /// the query that finds the row, so that a row of another environment is
    /// not found. `None` is every other caller: no environment confinement
    /// from the credential.
    pub fn api_key_environment(&self) -> Option<i32> {
        self.api_key_scope().and_then(|scope| scope.environment_id)
    }

    /// Create auth context for a deployment token
    /// Deployment tokens are associated with projects, not users
    pub fn new_deployment_token(
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        token_id: i32,
        token_name: String,
        permissions: Vec<DeploymentTokenPermission>,
    ) -> Self {
        Self {
            user: None, // Deployment tokens don't have an associated user
            source: AuthSource::DeploymentToken {
                project_id,
                environment_id,
                deployment_id,
                token_id,
                token_name,
                permissions: permissions.clone(),
            },
            effective_role: Role::Custom, // Use Custom role for deployment tokens
            custom_permissions: None,
            deployment_token_permissions: Some(permissions),
            delegation: None,
        }
    }

    pub fn has_permission(&self, permission: &Permission) -> bool {
        // A plugin's call: what the person holds and the plugin was granted.
        if let Some(delegation) = &self.delegation {
            return delegation.has_permission(permission);
        }

        // Deployment tokens are project-scoped machine credentials, not
        // control-plane principals. They may satisfy only the small set of
        // standard permissions that are explicitly mapped to deployment-token
        // permissions below; even deployment-token FullAccess must not become
        // blanket access to unrelated admin APIs such as UsersWrite or
        // SettingsWrite. Endpoints intended specifically for deployment tokens
        // should use has_deployment_permission instead.
        if self.is_deployment_token() {
            let Some(ref dt_permissions) = self.deployment_token_permissions else {
                return false;
            };

            let Some(required_dt_perm) = deployment_permission_for(permission) else {
                return false;
            };

            return dt_permissions
                .iter()
                .any(|dt_permission| dt_permission.grants(&required_dt_perm));
        }

        // Check custom permissions first
        if let Some(ref permissions) = self.custom_permissions {
            return permissions.contains(permission);
        }

        // Fall back to role-based permissions
        self.effective_role.has_permission(permission)
    }

    /// What a refusal for want of `permission` says. The token deploys give an
    /// app is held to its project's choice, so that names the setting. One a
    /// person made has permissions of its own, which the setting does not change.
    pub fn missing_permission_detail(&self, permission: &Permission) -> String {
        let refusal = format!("This operation requires the {permission} permission");
        let feature = deployment_permission_for(permission)
            .filter(|_| self.is_deployment_token())
            .and_then(|needed| {
                DeploymentApiFeature::ALL
                    .into_iter()
                    .find(|feature| feature.permissions().contains(&needed))
            });
        match feature {
            Some(feature) => format!(
                "{refusal}, which this token does not have. If a deploy gave the app the token, \
                 turn on '{}' under {DEPLOYMENT_API_ACCESS_SETTING}. If somebody made the token, \
                 change its permissions there",
                feature.as_str()
            ),
            None => refusal,
        }
    }

    /// Check if this deployment token has a specific deployment token permission
    pub fn has_deployment_permission(&self, permission: &DeploymentTokenPermission) -> bool {
        if let Some(ref permissions) = self.deployment_token_permissions {
            // FullAccess grants everything
            if permissions.contains(&DeploymentTokenPermission::FullAccess) {
                return true;
            }
            return permissions.contains(permission);
        }
        false
    }

    /// The first standard permission this principal lacks that is needed to
    /// hand `permission` to a deployment token, or `None` when the grant is
    /// within its own permissions.
    ///
    /// A deployment token must never carry more than the principal that
    /// created or edited it, the same ceiling API keys have.
    pub fn missing_permission_to_grant(
        &self,
        permission: &DeploymentTokenPermission,
    ) -> Option<Permission> {
        standard_permissions_behind(permission)
            .into_iter()
            .find(|required| !self.has_permission(required))
    }

    pub fn has_role(&self, role: &Role) -> bool {
        &self.effective_role == role
    }

    pub fn is_admin(&self) -> bool {
        self.has_role(&Role::Admin)
    }

    /// Whether this principal runs the *instance*, not merely some resource in
    /// it.
    ///
    /// A permission answers "may you do this kind of thing"; this answers "is
    /// this whole installation yours". They are different questions, and a
    /// handful of operations need the second one: anything whose blast radius is
    /// instance-wide by construction — every project at once, or the safety
    /// margin on a guard that spends the instance's money — has no path
    /// parameter for a project-scoped guard to narrow, so a project-scoped token
    /// or a per-project role must not reach it at all.
    ///
    /// Defined once, here, rather than re-derived at each call site: three
    /// separate copies of `is_admin() || has_role(PlatformAdmin)` is three
    /// chances for one of them to drift into a weaker bar than the operation it
    /// is standing in front of, which is precisely the class of bug this
    /// predicate exists to prevent.
    pub fn is_instance_admin(&self) -> bool {
        self.api_key_scope().is_none() && (self.is_admin() || self.has_role(&Role::PlatformAdmin))
    }

    /// Get the user ID if available
    /// Returns None for deployment tokens
    pub fn user_id(&self) -> i32 {
        self.user.as_ref().map(|u| u.id).unwrap_or(0)
    }

    /// Get the user ID as Option
    pub fn user_id_opt(&self) -> Option<i32> {
        self.user.as_ref().map(|u| u.id)
    }

    pub fn is_api_key(&self) -> bool {
        matches!(self.source, AuthSource::ApiKey { .. })
    }

    pub fn is_session(&self) -> bool {
        matches!(self.source, AuthSource::Session { .. })
    }

    pub fn is_cli_token(&self) -> bool {
        matches!(self.source, AuthSource::CliToken { .. })
    }

    pub fn is_deployment_token(&self) -> bool {
        matches!(self.source, AuthSource::DeploymentToken { .. })
    }

    /// Convert the authentication context into the stable principal shape used
    /// by sensitive-action policy implementations.
    ///
    /// A plugin's call has none: nobody is there to confirm the action.
    pub fn sensitive_action_principal(&self) -> Option<temps_core::SensitiveActionPrincipal> {
        if self.is_plugin_delegated() {
            return None;
        }
        match &self.source {
            AuthSource::Session {
                user,
                session_id: Some(session_id),
            } => Some(temps_core::SensitiveActionPrincipal::UserSession {
                user_id: user.id,
                session_id: *session_id,
                mfa_enabled: user.mfa_enabled,
            }),
            AuthSource::Session {
                session_id: None, ..
            } => None,
            AuthSource::ApiKey { user, key_id, .. } => {
                Some(temps_core::SensitiveActionPrincipal::ApiKey {
                    user_id: user.id,
                    key_id: *key_id,
                })
            }
            AuthSource::CliToken { user } => {
                Some(temps_core::SensitiveActionPrincipal::CliToken { user_id: user.id })
            }
            AuthSource::DeploymentToken { token_id, .. } => {
                Some(temps_core::SensitiveActionPrincipal::DeploymentToken {
                    token_id: *token_id,
                })
            }
        }
    }

    pub fn session_id(&self) -> Option<i32> {
        match &self.source {
            AuthSource::Session { session_id, .. } => *session_id,
            AuthSource::CliToken { .. }
            | AuthSource::ApiKey { .. }
            | AuthSource::DeploymentToken { .. } => None,
        }
    }

    pub fn api_key_info(&self) -> Option<(String, i32)> {
        match &self.source {
            AuthSource::ApiKey {
                key_name, key_id, ..
            } => Some((key_name.clone(), *key_id)),
            _ => None,
        }
    }

    /// Get deployment token info if this is a deployment token auth
    pub fn deployment_token_info(&self) -> Option<DeploymentTokenInfo> {
        match &self.source {
            AuthSource::DeploymentToken {
                project_id,
                environment_id,
                deployment_id,
                token_id,
                token_name,
                ..
            } => Some(DeploymentTokenInfo {
                project_id: *project_id,
                environment_id: *environment_id,
                deployment_id: *deployment_id,
                token_id: *token_id,
                token_name: token_name.clone(),
            }),
            _ => None,
        }
    }

    /// Get the project ID for deployment tokens
    pub fn project_id(&self) -> Option<i32> {
        match &self.source {
            AuthSource::DeploymentToken { project_id, .. } => Some(*project_id),
            AuthSource::ApiKey { scope, .. } => scope.as_ref().map(|scope| scope.project_id),
            _ => None,
        }
    }

    /// Get the deployment ID for deployment tokens
    pub fn deployment_id(&self) -> Option<i32> {
        match &self.source {
            AuthSource::DeploymentToken { deployment_id, .. } => *deployment_id,
            _ => None,
        }
    }

    /// Get the user, returning an error if this is a deployment token auth
    /// Use this for handlers that require a user
    pub fn require_user(&self) -> Result<&users::Model, &'static str> {
        self.user
            .as_ref()
            .ok_or("This endpoint requires user authentication. Deployment tokens are not allowed.")
    }

    /// Whether this auth context is permitted to act on `project_id`.
    ///
    /// A deployment token is bound to exactly one project at issuance. It must
    /// only ever touch that project. This is the tenant boundary that
    /// `permission_guard!` alone does NOT enforce: the guard proves the caller
    /// holds an explicitly mapped permission, not that the resource is theirs.
    ///
    /// Resource-scoped API keys obey the same project boundary. Unscoped keys
    /// and user/CLI auth rely on project-level ACLs handled elsewhere. This
    /// check stops a project-scoped machine credential
    /// from reaching another tenant's resources (cross-project IDOR).
    ///
    /// Handlers should prefer the [`project_scope_guard!`] macro, which turns a
    /// failure into an RFC 7807 403 response.
    pub fn is_scoped_to_project(&self, project_id: i32) -> bool {
        let within_credential = match self.project_id() {
            // Scoped credential: must match its bound project exactly.
            Some(token_project_id) => token_project_id == project_id,
            // Unscoped credential (user/API key/CLI/session): no per-project
            // confinement at this layer.
            None => true,
        };
        // A plugin's call is confined to the projects it was granted as well.
        within_credential
            && self
                .delegation
                .as_ref()
                .is_none_or(|delegation| delegation.enter_project(project_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deployment_token_ctx(
        project_id: i32,
        permissions: Vec<DeploymentTokenPermission>,
    ) -> AuthContext {
        AuthContext::new_deployment_token(
            project_id,
            None,
            None,
            1,
            "test-token".to_string(),
            permissions,
        )
    }

    #[test]
    fn deployment_token_storage_permissions_map_to_standard_permissions() {
        let blob_read = deployment_token_ctx(7, vec![DeploymentTokenPermission::BlobRead]);
        assert!(blob_read.has_permission(&Permission::BlobRead));
        assert!(!blob_read.has_permission(&Permission::BlobWrite));

        let kv_write = deployment_token_ctx(7, vec![DeploymentTokenPermission::KvWrite]);
        assert!(kv_write.has_permission(&Permission::KvWrite));
        assert!(!kv_write.has_permission(&Permission::KvDelete));
    }

    #[test]
    fn deployment_token_is_scoped_to_its_own_project() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);
        assert!(ctx.is_scoped_to_project(7));
    }

    #[test]
    fn deployment_token_rejected_for_other_project_even_with_full_access() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);
        assert!(
            !ctx.is_scoped_to_project(8),
            "a project-7 token must not be scoped to project 8"
        );
    }

    #[test]
    fn deployment_token_full_access_does_not_grant_control_plane_permissions() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);

        assert!(!ctx.has_permission(&Permission::UsersWrite));
        assert!(!ctx.has_permission(&Permission::SettingsWrite));
        assert!(!ctx.has_permission(&Permission::DeploymentTokensCreate));
    }

    #[test]
    fn deployment_token_full_access_only_grants_explicitly_mapped_standard_permissions() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);

        assert!(ctx.has_permission(&Permission::AnalyticsRead));
        assert!(ctx.has_permission(&Permission::AnalyticsWrite));
    }

    #[test]
    fn deployment_token_full_access_grants_emails_send() {
        // Deployed apps use their injected deployment token to call POST /emails;
        // FullAccess must keep satisfying EmailsSend.
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);
        assert!(ctx.has_permission(&Permission::EmailsSend));
    }

    #[test]
    fn deployment_token_emails_send_permission_grants_emails_send() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::EmailsSend]);
        assert!(ctx.has_permission(&Permission::EmailsSend));
        // ...but a narrow emails:send token must not gain analytics access.
        assert!(!ctx.has_permission(&Permission::AnalyticsRead));
        assert!(!ctx.has_permission(&Permission::AnalyticsWrite));
    }

    #[test]
    fn deployment_token_without_emails_send_is_denied_emails_send() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::AnalyticsRead]);
        assert!(!ctx.has_permission(&Permission::EmailsSend));
    }

    #[test]
    fn deployment_token_full_access_grants_ai_gateway_execute() {
        // Deployed apps use their injected deployment token to call the AI
        // gateway; the default auto-minted token carries FullAccess, so it
        // must satisfy AiGatewayExecute — same contract as EmailsSend.
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);
        assert!(ctx.has_permission(&Permission::AiGatewayExecute));
    }

    #[test]
    fn deployment_token_ai_gateway_permission_grants_only_ai_gateway() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::AiGatewayExecute]);
        assert!(ctx.has_permission(&Permission::AiGatewayExecute));
        // ...but a narrow ai_gateway:execute token must not gain other access.
        assert!(!ctx.has_permission(&Permission::EmailsSend));
        assert!(!ctx.has_permission(&Permission::AnalyticsRead));
    }

    #[test]
    fn deployment_token_without_ai_gateway_is_denied_ai_gateway_execute() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::AnalyticsRead]);
        assert!(!ctx.has_permission(&Permission::AiGatewayExecute));
        // AI gateway read/write management APIs stay control-plane only,
        // even for FullAccess tokens.
        let full = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);
        assert!(!full.has_permission(&Permission::AiGatewayRead));
        assert!(!full.has_permission(&Permission::AiGatewayWrite));
    }

    /// An app its project does not allow a feature is told which setting
    /// allows it. Nobody else is, and neither is an app asking for what no
    /// deployment token can do.
    #[test]
    fn a_refused_app_is_told_which_setting_allows_the_feature() {
        let app = deployment_token_ctx(7, vec![DeploymentTokenPermission::EventsWrite]);
        assert_eq!(
            app.missing_permission_detail(&Permission::KvWrite),
            "This operation requires the kv:write permission, which this token does not have. If \
             a deploy gave the app the token, turn on 'kv' under 'Access to the Temps API' in the \
             project's Settings, Deployment tokens. If somebody made the token, change its \
             permissions there"
        );
        for (caller, permission) in [
            (&app, Permission::UsersWrite),
            (
                &AuthContext::new_session(test_user(), Role::Reader),
                Permission::KvWrite,
            ),
        ] {
            assert_eq!(
                caller.missing_permission_detail(&permission),
                format!("This operation requires the {permission} permission")
            );
        }
    }

    #[test]
    fn deployment_token_rejected_for_other_project_with_narrow_permission() {
        let ctx = deployment_token_ctx(7, vec![DeploymentTokenPermission::AnalyticsRead]);
        assert!(ctx.is_scoped_to_project(7));
        assert!(!ctx.is_scoped_to_project(8));
    }

    fn test_user() -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id: 42,
            name: "Test User".to_string(),
            email: "user42@example.com".to_string(),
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

    #[test]
    fn user_role_cannot_grant_token_permissions_it_does_not_hold() {
        let user = AuthContext::new_session(test_user(), Role::User);
        for denied in [
            DeploymentTokenPermission::VisitorsEnrich,
            DeploymentTokenPermission::BlobDelete,
            DeploymentTokenPermission::KvDelete,
            DeploymentTokenPermission::FullAccess,
        ] {
            assert!(
                user.missing_permission_to_grant(&denied).is_some(),
                "a user must not be able to grant {}",
                denied.as_str()
            );
        }
        assert_eq!(
            user.missing_permission_to_grant(&DeploymentTokenPermission::VisitorsEnrich),
            Some(Permission::AnalyticsWrite)
        );
    }

    #[test]
    fn user_role_can_grant_token_permissions_it_holds() {
        let user = AuthContext::new_session(test_user(), Role::User);
        for allowed in [
            DeploymentTokenPermission::AnalyticsRead,
            DeploymentTokenPermission::EmailsSend,
            DeploymentTokenPermission::ErrorsRead,
            DeploymentTokenPermission::EventsWrite,
            DeploymentTokenPermission::AiGatewayExecute,
            DeploymentTokenPermission::FlagsRead,
            DeploymentTokenPermission::BlobRead,
            DeploymentTokenPermission::BlobWrite,
            DeploymentTokenPermission::KvRead,
            DeploymentTokenPermission::KvWrite,
        ] {
            assert_eq!(
                user.missing_permission_to_grant(&allowed),
                None,
                "a user holds what {} needs",
                allowed.as_str()
            );
        }
    }

    #[test]
    fn admin_can_grant_every_token_permission() {
        let admin = AuthContext::new_session(test_user(), Role::Admin);
        for permission in DeploymentTokenPermission::all() {
            assert_eq!(
                admin.missing_permission_to_grant(&permission),
                None,
                "an admin holds what {} needs",
                permission.as_str()
            );
        }
    }

    #[test]
    fn custom_api_key_can_grant_only_the_permissions_it_holds() {
        let key = AuthContext::new_api_key(
            test_user(),
            None,
            Some(vec![Permission::BlobRead, Permission::KvRead]),
            "ci".to_string(),
            7,
        );
        assert_eq!(
            key.missing_permission_to_grant(&DeploymentTokenPermission::BlobRead),
            None
        );
        assert_eq!(
            key.missing_permission_to_grant(&DeploymentTokenPermission::BlobWrite),
            Some(Permission::BlobWrite)
        );
        assert_eq!(
            key.missing_permission_to_grant(&DeploymentTokenPermission::EventsWrite),
            Some(Permission::OtelWrite)
        );
        assert!(key
            .missing_permission_to_grant(&DeploymentTokenPermission::FullAccess)
            .is_some());
    }

    #[test]
    fn grant_requirements_match_what_a_token_can_use() {
        // Every token permission that gates something must map to the standard
        // permission `has_permission` accepts for it, so the ceiling cannot
        // drift from the mapping tokens are checked against. `errors:read`,
        // `events:write` and `source_maps:write` are outside this mapping.
        for permission in DeploymentTokenPermission::all() {
            if matches!(
                permission,
                DeploymentTokenPermission::FullAccess
                    | DeploymentTokenPermission::ErrorsRead
                    | DeploymentTokenPermission::SourceMapsWrite
                    | DeploymentTokenPermission::EventsWrite
            ) {
                continue;
            }
            let token = deployment_token_ctx(7, vec![permission.clone()]);
            for required in standard_permissions_behind(&permission) {
                assert!(
                    token.has_permission(&required),
                    "a {} token should satisfy {}",
                    permission.as_str(),
                    required
                );
            }
        }
    }

    #[test]
    fn every_permission_a_token_can_use_is_a_grant_requirement() {
        // The other direction: if a token can satisfy a standard permission,
        // whoever hands out the token permission that satisfies it must be
        // required to hold it. A requirement dropped from
        // `standard_permissions_behind` would otherwise let a caller grant
        // more than it holds without any test noticing.
        let full = deployment_token_ctx(7, vec![DeploymentTokenPermission::FullAccess]);
        let usable: Vec<Permission> = Permission::all()
            .into_iter()
            .filter(|permission| full.has_permission(permission))
            .collect();
        assert!(!usable.is_empty(), "a full-access token can use something");

        for permission in usable {
            let granted_by: Vec<DeploymentTokenPermission> = DeploymentTokenPermission::all()
                .into_iter()
                .filter(|candidate| *candidate != DeploymentTokenPermission::FullAccess)
                .filter(|candidate| {
                    deployment_token_ctx(7, vec![candidate.clone()]).has_permission(&permission)
                })
                .collect();
            assert!(
                !granted_by.is_empty(),
                "{permission} is usable by a full-access token, so some token permission must grant it"
            );
            for candidate in granted_by {
                assert!(
                    standard_permissions_behind(&candidate).contains(&permission),
                    "granting {} gives a token {permission}, so it must require it",
                    candidate.as_str()
                );
            }
            assert!(
                standard_permissions_behind(&DeploymentTokenPermission::FullAccess)
                    .contains(&permission),
                "full access gives a token {permission}, so it must require it"
            );
        }
    }
}
