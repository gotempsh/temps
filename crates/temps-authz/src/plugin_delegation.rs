// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading the platform's API through a plugin, within what an administrator
//! granted that plugin (ADR-125).
//!
//! A plugin calls the API on behalf of a signed-in user. The call carries that
//! user's [`AuthContext`], narrowed by [`AuthContext::delegated_to_plugin`], so
//! the handler's own guards enforce the grant: nothing here lists paths, and a
//! new handler is covered by the guards it needs anyway.
//!
//! Three rules, all failing closed:
//!
//! 1. `has_permission` answers yes only when the user holds the permission
//!    *and* it was granted to the plugin.
//! 2. A project the guards let through must be one every permission the call
//!    used was granted for. Checked in both orders, because a handler may
//!    check the permission before or after it knows the project.
//! 3. When the handler answered, [`PluginDelegation::verify`] must confirm
//!    that a permission was checked at all and that a permission limited to
//!    some projects was tied to one of them. The answer is withheld otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;

use crate::context::AuthContext;
use crate::permissions::{Permission, Role};

/// Whether a plugin may be granted a permission, and how finely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginReadAccess {
    /// Reads data that belongs to a project: granted for every project or for
    /// chosen ones.
    PerProject,
    /// Reads data of the installation as a whole: granted or not.
    WholeInstance,
    /// Never granted to a plugin. The text names the protected area.
    Never(&'static str),
    /// Changes something, so it is not a read and cannot be granted this way.
    NotARead,
}

impl Permission {
    /// How a plugin may be granted this permission.
    ///
    /// Every permission is listed, so adding one to the catalogue does not
    /// compile until somebody decides whether plugins may have it.
    pub fn plugin_read_access(&self) -> PluginReadAccess {
        match self {
            Permission::ProjectsRead
            | Permission::DeploymentsRead
            | Permission::EnvironmentsRead
            | Permission::AnalyticsRead
            | Permission::CronsRead
            | Permission::FilesRead
            | Permission::FunnelRead
            | Permission::LogsRead
            | Permission::MetricsRead
            | Permission::PipelinesRead
            | Permission::SessionMetricsRead
            | Permission::SpeedInsightsRead
            | Permission::WebhooksRead
            | Permission::ErrorTrackingRead
            | Permission::EmailsRead
            | Permission::VulnerabilityScansRead
            | Permission::BlobRead
            | Permission::KvRead
            | Permission::FlagsRead
            | Permission::SurveysRead
            | Permission::StatusPageRead
            | Permission::OtelRead
            | Permission::StacksRead
            | Permission::EdgeRulesRead
            | Permission::WorkflowsRead => PluginReadAccess::PerProject,
            Permission::DomainsRead
            | Permission::BackupsRead
            | Permission::ExternalServicesRead
            | Permission::SettingsRead
            | Permission::DnsProvidersRead
            | Permission::RegistryLoginsRead
            | Permission::GithubRead
            | Permission::LoadBalancerRead
            | Permission::NotificationsRead
            | Permission::NotificationPreferencesRead
            | Permission::NotificationProvidersRead
            | Permission::PlatformInfoRead
            | Permission::SystemRead
            | Permission::GitProvidersRead
            | Permission::GitConnectionsRead
            | Permission::GitRepositoriesRead
            | Permission::EmailProvidersRead
            | Permission::EmailDomainsRead
            | Permission::AiGatewayRead => PluginReadAccess::WholeInstance,
            Permission::UsersRead
            | Permission::UsersWrite
            | Permission::UsersDelete
            | Permission::UsersCreate
            | Permission::UsersManage => PluginReadAccess::Never("Accounts, teams and roles"),
            Permission::SystemAdmin | Permission::ClusterCaRotate | Permission::PlatformUpdate => {
                PluginReadAccess::Never("Control of the installation itself")
            }
            Permission::SecretsRead
            | Permission::WorkflowPayloadsRead
            | Permission::ImportsRead
            | Permission::ImportsCreate
            | Permission::VaultAgentSessionsWrite => {
                PluginReadAccess::Never("Secrets and plaintext values")
            }
            Permission::ApiKeysRead
            | Permission::ApiKeysWrite
            | Permission::ApiKeysDelete
            | Permission::ApiKeysCreate
            | Permission::DeploymentTokensRead
            | Permission::DeploymentTokensWrite
            | Permission::DeploymentTokensCreate
            | Permission::DeploymentTokensDelete => PluginReadAccess::Never("API keys and tokens"),
            Permission::AuditRead => PluginReadAccess::Never("The audit log"),
            Permission::ApprovalsRead | Permission::ApprovalsWrite => {
                PluginReadAccess::Never("Approval requests and their settings")
            }
            Permission::DrivesRead | Permission::DrivesWrite => {
                PluginReadAccess::Never("Drives and the files on them")
            }
            Permission::ContainersExec
            | Permission::SandboxesRead
            | Permission::SandboxesWrite
            | Permission::SandboxesExec
            | Permission::SandboxesRuntimeEnvironment
            | Permission::WebSocketProxyConnect => {
                PluginReadAccess::Never("Command execution, sandboxes and tunnels")
            }
            Permission::ProjectsWrite
            | Permission::ProjectsDelete
            | Permission::ProjectsCreate
            | Permission::DeploymentsWrite
            | Permission::DeploymentsDelete
            | Permission::DeploymentsCreate
            | Permission::DomainsWrite
            | Permission::DomainsDelete
            | Permission::DomainsCreate
            | Permission::EnvironmentsWrite
            | Permission::EnvironmentsDelete
            | Permission::EnvironmentsCreate
            | Permission::AnalyticsWrite
            | Permission::BackupsWrite
            | Permission::BackupsDelete
            | Permission::BackupsCreate
            | Permission::DatabaseBackupsCreate
            | Permission::CronsWrite
            | Permission::CronsDelete
            | Permission::CronsCreate
            | Permission::ExternalServicesWrite
            | Permission::ExternalServicesDelete
            | Permission::ExternalServicesCreate
            | Permission::SettingsWrite
            | Permission::DnsProvidersWrite
            | Permission::RegistryLoginsWrite
            | Permission::DnsAutomationWrite
            | Permission::FilesWrite
            | Permission::FilesDelete
            | Permission::FilesUpload
            | Permission::FunnelWrite
            | Permission::GithubWrite
            | Permission::GithubConnect
            | Permission::LoadBalancerWrite
            | Permission::LogsWrite
            | Permission::LogsDelete
            | Permission::NotificationsWrite
            | Permission::NotificationPreferencesWrite
            | Permission::NotificationProvidersWrite
            | Permission::NotificationProvidersCreate
            | Permission::NotificationProvidersDelete
            | Permission::PipelinesWrite
            | Permission::PipelinesCreate
            | Permission::PipelinesDelete
            | Permission::PipelinesExecute
            | Permission::WebhooksWrite
            | Permission::WebhooksCreate
            | Permission::WebhooksDelete
            | Permission::ErrorTrackingWrite
            | Permission::ErrorTrackingCreate
            | Permission::GitProvidersWrite
            | Permission::GitProvidersCreate
            | Permission::GitProvidersDelete
            | Permission::GitConnectionsWrite
            | Permission::GitConnectionsCreate
            | Permission::GitConnectionsDelete
            | Permission::GitRepositoriesSync
            | Permission::GitRepositoriesCreate
            | Permission::GitRepositoriesWrite
            | Permission::EmailProvidersWrite
            | Permission::EmailProvidersCreate
            | Permission::EmailProvidersDelete
            | Permission::EmailDomainsWrite
            | Permission::EmailDomainsCreate
            | Permission::EmailDomainsDelete
            | Permission::EmailsSend
            | Permission::EmailsValidate
            | Permission::VulnerabilityScansWrite
            | Permission::VulnerabilityScansCreate
            | Permission::VulnerabilityScansDelete
            | Permission::BlobWrite
            | Permission::BlobDelete
            | Permission::KvWrite
            | Permission::KvDelete
            | Permission::FlagsWrite
            | Permission::FlagsDelete
            | Permission::SurveysWrite
            | Permission::AnalyticsPersonsDelete
            | Permission::StatusPageWrite
            | Permission::StatusPageCreate
            | Permission::StatusPageDelete
            | Permission::OtelWrite
            | Permission::AiGatewayWrite
            | Permission::AiGatewayExecute
            | Permission::StacksWrite
            | Permission::StacksDelete
            | Permission::StacksCreate
            | Permission::EdgeRulesWrite
            | Permission::WorkflowsWrite
            | Permission::WorkflowRunsCreate
            | Permission::WorkflowRunsWrite
            | Permission::WorkflowRunsDelete
            | Permission::WorkflowEventsCreate => PluginReadAccess::NotARead,
        }
    }
}

/// The projects a permission was granted for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantedProjects {
    /// Every project, including ones created later.
    All,
    /// These projects and no others.
    Only(BTreeSet<i32>),
}

impl GrantedProjects {
    pub fn contains(&self, project_id: i32) -> bool {
        match self {
            Self::All => true,
            Self::Only(projects) => projects.contains(&project_id),
        }
    }

    pub fn is_limited(&self) -> bool {
        matches!(self, Self::Only(_))
    }

    /// Everything either of the two covers.
    pub fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Only(mut left), Self::Only(right)) => {
                left.extend(right);
                Self::Only(left)
            }
            _ => Self::All,
        }
    }
}

/// Why a plugin's read was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegationDenial {
    /// The manifest of the plugin does not ask for this permission.
    NotRequested(Permission),
    /// An administrator has not granted it.
    NotGranted(Permission),
    /// It is granted, but not for the project the data belongs to.
    NotGrantedForProject {
        permission: Permission,
        project_id: i32,
    },
    /// No plugin may reach this, whatever was granted.
    NeverDelegable(&'static str),
    /// The user the plugin acts for may not do this either.
    CallerLacks(Option<Permission>),
    /// The endpoint answers across projects, and the permission is limited to
    /// some of them.
    NotTiedToAProject(Permission),
    /// The endpoint checked no permission, so there is nothing a grant could
    /// have allowed.
    NoPermissionChecked,
}

#[derive(Debug, Default)]
struct Observed {
    /// Permissions a guard asked for and got.
    used: Vec<Permission>,
    /// Projects a guard let through.
    projects: BTreeSet<i32>,
    /// Permissions whose projects the handler applied to its own query.
    filtered: Vec<Permission>,
    /// Projects such a filtered list returned, for the record of the read.
    listed: BTreeSet<i32>,
    /// The most recent refusal.
    denial: Option<DelegationDenial>,
}

/// What one call by a plugin may read, and what its guards have seen so far.
///
/// Built for one call and dropped with it: a changed grant applies to the next
/// call.
#[derive(Debug)]
pub struct PluginDelegation {
    caller: AuthContext,
    requested: Vec<Permission>,
    granted: BTreeMap<String, GrantedProjects>,
    observed: Mutex<Observed>,
}

impl PluginDelegation {
    /// `requested` is what the approved manifest asks for, `granted` what an
    /// administrator allowed. A permission no plugin may hold is dropped here
    /// too, so a stored grant can never outlive that decision.
    pub fn new(
        caller: AuthContext,
        requested: impl IntoIterator<Item = Permission>,
        granted: impl IntoIterator<Item = (Permission, GrantedProjects)>,
    ) -> Self {
        Self {
            caller,
            requested: requested.into_iter().collect(),
            granted: granted
                .into_iter()
                .filter(|(permission, _)| {
                    matches!(
                        permission.plugin_read_access(),
                        PluginReadAccess::PerProject | PluginReadAccess::WholeInstance
                    )
                })
                .map(|(permission, projects)| (permission.to_string(), projects))
                .collect(),
            observed: Mutex::new(Observed::default()),
        }
    }

    /// A poisoned lock means a guard panicked halfway: nothing it recorded can
    /// be trusted, so the caller treats it as a refusal.
    fn observed(&self) -> Option<std::sync::MutexGuard<'_, Observed>> {
        self.observed.lock().ok()
    }

    /// Whether `permission` is available, and why not when it is not.
    pub fn decide(&self, permission: &Permission) -> Result<&GrantedProjects, DelegationDenial> {
        match permission.plugin_read_access() {
            PluginReadAccess::Never(area) => return Err(DelegationDenial::NeverDelegable(area)),
            PluginReadAccess::NotARead => {
                return Err(DelegationDenial::NeverDelegable(
                    "Changing something through a read",
                ))
            }
            PluginReadAccess::PerProject | PluginReadAccess::WholeInstance => {}
        }
        let Some(projects) = self.granted.get(&permission.to_string()) else {
            return Err(if self.requested.contains(permission) {
                DelegationDenial::NotGranted(*permission)
            } else {
                DelegationDenial::NotRequested(*permission)
            });
        };
        if !self.caller.has_permission(permission) {
            return Err(DelegationDenial::CallerLacks(Some(*permission)));
        }
        Ok(projects)
    }

    pub(crate) fn has_permission(&self, permission: &Permission) -> bool {
        let Some(mut observed) = self.observed() else {
            return false;
        };
        let outcome = self.decide(permission).and_then(|projects| {
            match observed.projects.iter().find(|id| !projects.contains(**id)) {
                Some(project_id) => Err(DelegationDenial::NotGrantedForProject {
                    permission: *permission,
                    project_id: *project_id,
                }),
                None => Ok(()),
            }
        });
        match outcome {
            Ok(()) => {
                if !observed.used.contains(permission) {
                    observed.used.push(*permission);
                }
                true
            }
            Err(denial) => {
                observed.denial = Some(denial);
                false
            }
        }
    }

    /// Record that a guard is about to let `project_id` through, unless a
    /// permission this call already used was not granted for it.
    pub(crate) fn enter_project(&self, project_id: i32) -> bool {
        let Some(mut observed) = self.observed() else {
            return false;
        };
        let outside = observed.used.iter().copied().find(|permission| {
            !self
                .decide(permission)
                .is_ok_and(|projects| projects.contains(project_id))
        });
        match outside {
            Some(permission) => {
                observed.denial = Some(DelegationDenial::NotGrantedForProject {
                    permission,
                    project_id,
                });
                false
            }
            None => {
                observed.projects.insert(project_id);
                true
            }
        }
    }

    /// The projects a handler that lists across projects must restrict its
    /// query to, when the permission is limited to some.
    pub(crate) fn filter_for(&self, permission: &Permission) -> Option<Vec<i32>> {
        let limited = match self.decide(permission) {
            Ok(GrantedProjects::All) => None,
            Ok(GrantedProjects::Only(projects)) => Some(projects.iter().copied().collect()),
            Err(_) => Some(Vec::new()),
        };
        if let Some(mut observed) = self.observed() {
            if !observed.filtered.contains(permission) {
                observed.filtered.push(*permission);
            }
        }
        limited
    }

    pub(crate) fn record_never(&self, area: &'static str) {
        if let Some(mut observed) = self.observed() {
            observed.denial = Some(DelegationDenial::NeverDelegable(area));
        }
    }

    pub(crate) fn caller_is_instance_admin(&self) -> bool {
        self.caller.is_admin() || self.caller.has_role(&Role::PlatformAdmin)
    }

    /// The refusal a guard recorded last, if any.
    pub fn last_denial(&self) -> Option<DelegationDenial> {
        self.observed().and_then(|observed| observed.denial.clone())
    }

    /// The permissions the handler's guards asked for and got.
    pub fn used_permissions(&self) -> Vec<Permission> {
        self.observed()
            .map(|observed| observed.used.clone())
            .unwrap_or_default()
    }

    /// The projects the handler's guards let through, and those a list
    /// filtered by the grant returned.
    pub fn projects(&self) -> Vec<i32> {
        self.observed()
            .map(|observed| observed.projects.union(&observed.listed).copied().collect())
            .unwrap_or_default()
    }

    pub(crate) fn record_listed(&self, projects: impl IntoIterator<Item = i32>) {
        if let Some(mut observed) = self.observed() {
            observed.listed.extend(projects);
        }
    }

    /// Whether the handler's answer may be handed to the plugin.
    ///
    /// The guards already refused what they could see. This catches what they
    /// could not: an endpoint with no guard, one that answers across projects,
    /// and a permission used after the project it does not cover.
    pub fn verify(&self) -> Result<(), DelegationDenial> {
        let Some(observed) = self.observed() else {
            return Err(DelegationDenial::NoPermissionChecked);
        };
        if observed.used.is_empty() {
            return Err(DelegationDenial::NoPermissionChecked);
        }
        for permission in &observed.used {
            let projects = self.decide(permission)?;
            if let Some(project_id) = observed.projects.iter().find(|id| !projects.contains(**id)) {
                return Err(DelegationDenial::NotGrantedForProject {
                    permission: *permission,
                    project_id: *project_id,
                });
            }
            if projects.is_limited()
                && observed.projects.is_empty()
                && !observed.filtered.contains(permission)
            {
                return Err(DelegationDenial::NotTiedToAProject(*permission));
            }
        }
        Ok(())
    }
}

impl AuthContext {
    /// This user's access as a plugin may use it: what `delegation` allows and
    /// nothing else.
    ///
    /// The result holds no role and no permission of its own, so code that
    /// looks at either directly sees nothing. It carries no session, so it can
    /// never pass a check that asks the person to confirm again. An API key
    /// keeps its resource scope.
    pub fn delegated_to_plugin(
        &self,
        requested: impl IntoIterator<Item = Permission>,
        granted: impl IntoIterator<Item = (Permission, GrantedProjects)>,
    ) -> (Self, Arc<PluginDelegation>) {
        let delegation = Arc::new(PluginDelegation::new(self.clone(), requested, granted));
        let narrowed = self.without_own_authority(delegation.clone());
        (narrowed, delegation)
    }

    /// Whether this call is made by a plugin within a narrowed grant.
    pub fn is_plugin_delegated(&self) -> bool {
        self.delegation().is_some()
    }

    /// Whether team membership does not restrict this principal's projects.
    ///
    /// Asks about the person behind the call, so an administrator's plugin
    /// call is not refused for a missing membership. What the plugin may read
    /// is decided by its own grant, whoever calls.
    pub fn bypasses_project_membership(&self) -> bool {
        match self.delegation() {
            Some(delegation) => delegation.caller_is_instance_admin(),
            None => self.is_admin() || self.has_role(&Role::PlatformAdmin),
        }
    }

    /// The projects a list across projects must be restricted to for this
    /// call, or `None` when the grant does not restrict it.
    ///
    /// A handler that calls this must apply the answer to its query, so that
    /// totals and paging match. Without it, a list across projects is refused
    /// to a plugin whose permission is limited to some projects.
    pub fn delegated_project_filter(&self, permission: &Permission) -> Option<Vec<i32>> {
        self.delegation()?.filter_for(permission)
    }

    /// Record the projects a list returned to a plugin, so the record of the
    /// read names them. Nothing for a call that is not a plugin's.
    ///
    /// A handler that filters by [`AuthContext::delegated_project_filter`]
    /// calls it with the projects of the page it answers with. It proves
    /// nothing: the filter is what keeps the list inside the grant.
    pub fn record_delegated_listing(&self, projects: impl IntoIterator<Item = i32>) {
        if let Some(delegation) = self.delegation() {
            delegation.record_listed(projects);
        }
    }

    /// The refusal for a project outside the plugin's grant, used by the
    /// project guards.
    #[doc(hidden)]
    pub fn refuse_delegated_project(&self, project_id: i32) -> Option<Problem> {
        let delegation = self.delegation()?;
        if delegation.enter_project(project_id) {
            return None;
        }
        Some(
            ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/plugin-project-not-granted")
                .title("Not Granted For This Project")
                .detail("This plugin was not granted access to the project this data belongs to")
                .build(),
        )
    }
}

/// Keeps plugins out of every route of `router`, whatever they were granted.
///
/// For areas no plugin may read even where a handler checks no permission of
/// its own: sign-in, accounts, credentials, plugin management, sandboxes.
/// Apply it where the routes are assembled. Only calls narrowed by
/// [`AuthContext::delegated_to_plugin`] are refused.
pub fn never_for_plugins<S>(router: Router<S>, area: &'static str) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.route_layer(axum::middleware::from_fn(
        move |request: Request, next: Next| refuse_plugin_delegation(area, request, next),
    ))
}

async fn refuse_plugin_delegation(area: &'static str, request: Request, next: Next) -> Response {
    let delegation = request
        .extensions()
        .get::<AuthContext>()
        .and_then(AuthContext::delegation)
        .cloned();
    if let Some(delegation) = delegation {
        delegation.record_never(area);
        return ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_("https://temps.sh/probs/never-available-to-plugins")
            .title("Never Available To Plugins")
            .detail(format!("{area} can never be read by a plugin"))
            .build()
            .into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ApiKeyScope;
    use axum::routing::get;
    use temps_core::ProjectAccessChecker;
    use temps_entities::users;
    use tower::ServiceExt;

    const PROJECT_A: i32 = 11;
    const PROJECT_B: i32 = 22;

    fn user() -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id: 42,
            name: "Test User".to_string(),
            email: "user@example.com".to_string(),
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

    fn admin() -> AuthContext {
        AuthContext::new_persisted_session(user(), Role::Admin, 5)
    }

    fn only(projects: &[i32]) -> GrantedProjects {
        GrantedProjects::Only(projects.iter().copied().collect())
    }

    /// Requests every permission there is and grants `granted`.
    fn delegated(
        caller: &AuthContext,
        granted: &[(Permission, GrantedProjects)],
    ) -> (AuthContext, Arc<PluginDelegation>) {
        caller.delegated_to_plugin(Permission::all(), granted.iter().cloned())
    }

    struct Members(bool);

    #[async_trait::async_trait]
    impl ProjectAccessChecker for Members {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.0)
        }
    }

    fn members(allowed: bool) -> Option<Arc<dyn ProjectAccessChecker>> {
        Some(Arc::new(Members(allowed)))
    }

    /// What the scan list handler does: a permission, then the project.
    async fn scans_of(
        auth: &AuthContext,
        project_id: i32,
        checker: Option<Arc<dyn ProjectAccessChecker>>,
    ) -> Result<(), Problem> {
        crate::permission_guard!(auth, VulnerabilityScansRead);
        crate::project_access_guard!(auth, project_id, checker);
        Ok(())
    }

    /// What a handler that loads a record by its own id does.
    async fn scan_by_id(auth: &AuthContext, owner: i32) -> Result<(), Problem> {
        crate::permission_guard!(auth, VulnerabilityScansRead);
        crate::project_scope_guard!(auth, owner);
        Ok(())
    }

    async fn deployment_of(
        auth: &AuthContext,
        project_id: i32,
        checker: Option<Arc<dyn ProjectAccessChecker>>,
    ) -> Result<(), Problem> {
        crate::project_permission_guard!(auth, DeploymentsRead, project_id, checker);
        Ok(())
    }

    #[tokio::test]
    async fn a_grant_for_one_project_reaches_that_project_only() {
        let granted = [(Permission::VulnerabilityScansRead, only(&[PROJECT_A]))];

        let (auth, delegation) = delegated(&admin(), &granted);
        assert!(scans_of(&auth, PROJECT_A, None).await.is_ok());
        assert_eq!(delegation.verify(), Ok(()));
        assert_eq!(delegation.projects(), vec![PROJECT_A]);

        for by_id in [false, true] {
            let (auth, delegation) = delegated(&admin(), &granted);
            let refused = if by_id {
                scan_by_id(&auth, PROJECT_B).await
            } else {
                scans_of(&auth, PROJECT_B, None).await
            };
            assert_eq!(
                refused.expect_err("project B").status_code,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                delegation.last_denial(),
                Some(DelegationDenial::NotGrantedForProject {
                    permission: Permission::VulnerabilityScansRead,
                    project_id: PROJECT_B,
                })
            );
        }
    }

    #[tokio::test]
    async fn the_project_permission_guard_is_confined_too() {
        let granted = [(Permission::DeploymentsRead, only(&[PROJECT_A]))];
        let (auth, _) = delegated(&admin(), &granted);
        assert!(deployment_of(&auth, PROJECT_A, None).await.is_ok());
        let (auth, _) = delegated(&admin(), &granted);
        assert!(deployment_of(&auth, PROJECT_B, None).await.is_err());
    }

    #[test]
    fn each_refusal_says_which_step_is_missing() {
        let scans = Permission::VulnerabilityScansRead;
        let asked = admin().delegated_to_plugin([scans], []);
        assert!(!asked.0.has_permission(&scans));
        assert_eq!(
            asked.1.last_denial(),
            Some(DelegationDenial::NotGranted(scans))
        );

        let not_asked = admin().delegated_to_plugin([], []);
        assert!(!not_asked.0.has_permission(&scans));
        assert_eq!(
            not_asked.1.last_denial(),
            Some(DelegationDenial::NotRequested(scans))
        );

        let never = delegated(&admin(), &[(Permission::SecretsRead, GrantedProjects::All)]);
        assert!(!never.0.has_permission(&Permission::SecretsRead));
        assert!(matches!(
            never.1.last_denial(),
            Some(DelegationDenial::NeverDelegable(_))
        ));
    }

    #[test]
    fn a_plugin_never_gets_more_than_the_person_it_acts_for() {
        let weak = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsRead]),
            "key".to_string(),
            1,
        );
        let (auth, delegation) = delegated(
            &weak,
            &[
                (Permission::VulnerabilityScansRead, GrantedProjects::All),
                (Permission::ProjectsRead, GrantedProjects::All),
            ],
        );
        assert!(auth.has_permission(&Permission::ProjectsRead));
        assert!(!auth.has_permission(&Permission::VulnerabilityScansRead));
        assert_eq!(
            delegation.last_denial(),
            Some(DelegationDenial::CallerLacks(Some(
                Permission::VulnerabilityScansRead
            )))
        );
    }

    #[tokio::test]
    async fn team_membership_of_the_person_still_decides() {
        let granted = [(Permission::VulnerabilityScansRead, GrantedProjects::All)];
        let member = AuthContext::new_session(user(), Role::User);
        let (auth, _) = delegated(&member, &granted);
        assert!(scans_of(&auth, PROJECT_A, members(true)).await.is_ok());
        let (auth, _) = delegated(&member, &granted);
        assert!(scans_of(&auth, PROJECT_A, members(false)).await.is_err());
        // An administrator is not restricted by membership, so neither is the
        // plugin that acts for one.
        let (auth, _) = delegated(&admin(), &granted);
        assert!(scans_of(&auth, PROJECT_A, members(false)).await.is_ok());
    }

    #[test]
    fn the_scope_of_an_api_key_still_applies() {
        let key = AuthContext::new_api_key(user(), Some(Role::Admin), None, "key".to_string(), 1)
            .with_api_key_scope(Some(ApiKeyScope {
                project_id: PROJECT_A,
                environment_id: None,
            }));
        let (auth, delegation) = delegated(
            &key,
            &[(Permission::VulnerabilityScansRead, GrantedProjects::All)],
        );
        assert!(auth.is_scoped_to_project(PROJECT_A));
        assert!(!auth.is_scoped_to_project(PROJECT_B));
        assert_eq!(delegation.projects(), vec![PROJECT_A]);
    }

    #[test]
    fn the_narrowed_context_holds_no_authority_of_its_own() {
        let (auth, _) = delegated(&admin(), &[]);
        assert!(!auth.is_admin());
        assert!(!auth.is_instance_admin());
        assert_eq!(auth.session_id(), None);
        assert!(auth.sensitive_action_principal().is_none());
        for permission in Permission::all() {
            assert!(!auth.has_permission(&permission), "{permission}");
        }
        assert_eq!(auth.custom_permissions, Some(Vec::new()));

        // An API key would otherwise still name itself to a step-up check.
        let key = AuthContext::new_api_key(user(), Some(Role::Admin), None, "key".to_string(), 1);
        let (auth, _) = delegated(&key, &[]);
        assert!(auth.sensitive_action_principal().is_none());
    }

    #[test]
    fn only_reads_outside_the_protected_areas_can_be_granted() {
        // Every permission granted: the protected ones still answer no.
        let everything = Permission::all()
            .into_iter()
            .map(|permission| (permission, GrantedProjects::All))
            .collect::<Vec<_>>();
        for permission in Permission::all() {
            let (auth, _) = delegated(&admin(), &everything);
            let name = permission.to_string();
            let allowed = auth.has_permission(&permission);
            assert!(!allowed || name.ends_with(":read"), "{name}");
            for area in [
                "users:",
                "system:admin",
                "secrets:",
                "api_keys:",
                "deployment_tokens:",
                "sandboxes:",
                "containers:",
                "audit:",
                "imports:",
                "workflow_payloads:",
            ] {
                assert!(!allowed || !name.starts_with(area), "{name}");
            }
        }
        let (auth, _) = delegated(&admin(), &everything);
        assert!(!auth.has_permission(&Permission::ContainersExec));
        assert!(!auth.has_permission(&Permission::ClusterCaRotate));
    }

    #[test]
    fn an_endpoint_that_checks_nothing_is_withheld() {
        let (_, delegation) = delegated(
            &admin(),
            &[(Permission::ProjectsRead, GrantedProjects::All)],
        );
        assert_eq!(
            delegation.verify(),
            Err(DelegationDenial::NoPermissionChecked)
        );
    }

    #[test]
    fn a_list_across_projects_needs_a_filter_when_the_grant_is_limited() {
        let projects = Permission::ProjectsRead;
        let (auth, delegation) = delegated(&admin(), &[(projects, only(&[PROJECT_A]))]);
        assert!(auth.has_permission(&projects));
        assert_eq!(
            delegation.verify(),
            Err(DelegationDenial::NotTiedToAProject(projects))
        );

        assert_eq!(
            auth.delegated_project_filter(&projects),
            Some(vec![PROJECT_A])
        );
        assert_eq!(delegation.verify(), Ok(()));

        // Not limited: no filter, and nothing to prove.
        let (auth, delegation) = delegated(&admin(), &[(projects, GrantedProjects::All)]);
        assert!(auth.has_permission(&projects));
        assert_eq!(auth.delegated_project_filter(&projects), None);
        assert_eq!(delegation.verify(), Ok(()));

        // Not a plugin's call at all.
        assert_eq!(admin().delegated_project_filter(&projects), None);
    }

    #[test]
    fn what_a_filtered_list_returned_is_recorded_and_proves_nothing() {
        let projects = Permission::ProjectsRead;
        let (auth, delegation) = delegated(&admin(), &[(projects, only(&[PROJECT_A]))]);
        assert!(auth.has_permission(&projects));
        // Recorded, but a list that did not filter is still refused.
        auth.record_delegated_listing([PROJECT_A]);
        assert_eq!(delegation.projects(), vec![PROJECT_A]);
        assert_eq!(
            delegation.verify(),
            Err(DelegationDenial::NotTiedToAProject(projects))
        );
        auth.delegated_project_filter(&projects);
        assert_eq!(delegation.verify(), Ok(()));
        // Nothing to record on a call that is not a plugin's.
        admin().record_delegated_listing([PROJECT_A]);
    }

    #[test]
    fn a_filter_for_one_permission_does_not_cover_another() {
        let (auth, delegation) = delegated(
            &admin(),
            &[
                (Permission::ProjectsRead, only(&[PROJECT_A])),
                (Permission::DeploymentsRead, only(&[PROJECT_A])),
            ],
        );
        assert!(auth.has_permission(&Permission::ProjectsRead));
        assert!(auth.has_permission(&Permission::DeploymentsRead));
        auth.delegated_project_filter(&Permission::ProjectsRead);
        assert_eq!(
            delegation.verify(),
            Err(DelegationDenial::NotTiedToAProject(
                Permission::DeploymentsRead
            ))
        );
    }

    #[test]
    fn a_permission_asked_for_after_the_project_is_held_to_it() {
        let granted = [
            (Permission::ProjectsRead, only(&[PROJECT_A, PROJECT_B])),
            (Permission::DeploymentsRead, only(&[PROJECT_A])),
        ];
        let (auth, delegation) = delegated(&admin(), &granted);
        assert!(auth.has_permission(&Permission::ProjectsRead));
        assert!(auth.is_scoped_to_project(PROJECT_B));
        assert!(!auth.has_permission(&Permission::DeploymentsRead));
        assert_eq!(delegation.verify(), Ok(()));

        // Asked for first, it keeps the call out of project B altogether.
        let (auth, _) = delegated(&admin(), &granted);
        assert!(auth.has_permission(&Permission::DeploymentsRead));
        assert!(!auth.is_scoped_to_project(PROJECT_B));
    }

    #[test]
    fn a_list_that_filters_by_project_reveals_only_the_granted_ones() {
        let (auth, delegation) =
            delegated(&admin(), &[(Permission::EmailsRead, only(&[PROJECT_A]))]);
        assert!(auth.has_permission(&Permission::EmailsRead));
        let visible = [PROJECT_A, PROJECT_B, 33]
            .into_iter()
            .filter(|id| auth.is_scoped_to_project(*id))
            .collect::<Vec<_>>();
        assert_eq!(visible, vec![PROJECT_A]);
        assert_eq!(delegation.verify(), Ok(()));
    }

    #[test]
    fn two_grants_for_one_permission_add_up() {
        assert_eq!(only(&[1]).union(only(&[2])), only(&[1, 2]));
        assert_eq!(only(&[1]).union(GrantedProjects::All), GrantedProjects::All);
    }

    #[tokio::test]
    async fn protected_routes_refuse_a_plugin_and_nobody_else() {
        let router = || {
            never_for_plugins(
                Router::new().route("/auth/sessions", get(|| async { "sessions" })),
                "Sign-in and sessions",
            )
        };
        let request = |auth: Option<AuthContext>| {
            let mut request = Request::builder()
                .uri("/auth/sessions")
                .body(axum::body::Body::empty())
                .expect("request");
            if let Some(auth) = auth {
                request.extensions_mut().insert(auth);
            }
            request
        };

        for open in [None, Some(admin())] {
            let response = router().oneshot(request(open)).await.expect("response");
            assert_eq!(response.status(), StatusCode::OK);
        }

        let everything = Permission::all()
            .into_iter()
            .map(|permission| (permission, GrantedProjects::All))
            .collect::<Vec<_>>();
        let (auth, delegation) = delegated(&admin(), &everything);
        let response = router()
            .oneshot(request(Some(auth)))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            delegation.last_denial(),
            Some(DelegationDenial::NeverDelegable("Sign-in and sessions"))
        );
    }

    /// What no permission covers is kept from plugins where its routes are
    /// put together. This fails when one of those places loses its guard, so
    /// that removing it is a decision and not an accident.
    #[test]
    fn every_protected_area_still_refuses_plugins() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for source in [
            "temps-ai-agents/src/handlers/secrets.rs",
            "temps-ai-chat/src/plugin.rs",
            "temps-auth/src/apikey_plugin.rs",
            "temps-auth/src/plugin.rs",
            "temps-config-handlers/src/handler.rs",
            "temps-environments/src/handlers/handler.rs",
            "temps-external-plugins/src/plugin.rs",
            "temps-providers/src/handlers/handlers.rs",
            "temps-sandbox/src/plugin.rs",
            "temps-service-access/src/plugin.rs",
            "temps-teams/src/plugin.rs",
        ] {
            let text = std::fs::read_to_string(crates.join(source))
                .unwrap_or_else(|error| panic!("{source}: {error}"));
            assert!(
                text.contains("never_for_plugins("),
                "{source} no longer keeps its routes from plugins"
            );
        }
    }
}
