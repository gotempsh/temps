// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may reach a sandbox, and how far.
//!
//! A sandbox belongs to the user who created it. A durable **workspace**
//! attached to a project (see
//! [`temps_entities::sandboxes::Model::project_shared_workspace`]) can also be
//! reached by the project's members, through the project's **explicit** team
//! grants and at the level their project permissions allow:
//!
//! | Action | Project permissions needed |
//! |---|---|
//! | [`SandboxAction::Read`] | `sandboxes:read` |
//! | [`SandboxAction::Write`] | `sandboxes:read`, `sandboxes:write` |
//! | [`SandboxAction::Exec`] | `sandboxes:read`, `sandboxes:exec` |
//! | [`SandboxAction::Manage`] | `sandboxes:read`, `sandboxes:write`, `projects:write` |
//!
//! With the fixed team roles that is: `viewer` reads, `deployer` also writes
//! and runs commands, `admin` and `owner` can also destroy it.
//!
//! What this deliberately does **not** do:
//!
//! - A project with **no** team grants shares nothing. The teams checker
//!   treats such a project as open to everyone; for a workspace, which can
//!   hold the creator's secrets, that would be a silent widening, so "no
//!   grants" keeps it creator-only.
//! - Instance administrators get no implicit access to other users'
//!   workspaces. Sandboxes have always been creator-only for administrators
//!   too; an administrator who should work in a project's workspaces is
//!   granted the project like anyone else.
//! - Deployment tokens never reach a sandbox, of their own project or any
//!   other.
//! - A caller whose credential is scoped to one project (a project-scoped
//!   API key) reaches shared workspaces of that project only.
//! - Internal callers that pass a bare `user_id` ([`SandboxCaller::Creator`])
//!   stay creator-only; only the HTTP handlers opt in with
//!   [`SandboxCaller::User`].
//!
//! A caller who cannot read a sandbox gets the same `NotFound` a missing one
//! gives, so its existence is not disclosed. A caller who can read it but not
//! perform the action gets [`SandboxError::ActionNotGranted`] (403). When the
//! grant check itself fails the request fails
//! ([`SandboxError::AccessCheckFailed`], 500, cause in the server log only)
//! instead of answering "not found" for a workspace that is still there.
//!
//! A stream a project member opened (a job's log tail, a terminal) was
//! authorized when it opened; [`SandboxService::access_ended`] re-checks it
//! while it runs, so revoking the grant ends it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use serde::Serialize;
use temps_auth::permissions::Permission;
use temps_core::{AuditContext, AuditOperation};
use temps_entities::{sandboxes, users};

use super::{SandboxService, SandboxSummary};
use crate::error::SandboxError;
use crate::services::public_id;

/// Who is asking for a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxCaller {
    /// Only the sandbox's creator qualifies. What a bare `user_id` converts
    /// to, so internal callers keep the creator-only behaviour they had.
    Creator(i32),
    /// A signed-in user (session, CLI token or API key): the creator, or a
    /// member of the sandbox's project through an explicit team grant.
    User {
        user_id: i32,
        /// The project the credential is confined to (a project-scoped API
        /// key), if any. Shared workspaces of other projects stay hidden.
        credential_project: Option<i32>,
    },
    /// A deployment token. Never reaches a sandbox.
    DeploymentToken { project_id: Option<i32> },
}

impl From<i32> for SandboxCaller {
    fn from(user_id: i32) -> Self {
        SandboxCaller::Creator(user_id)
    }
}

impl SandboxCaller {
    /// The user behind the call, if there is one.
    pub fn user_id(&self) -> Option<i32> {
        match *self {
            SandboxCaller::Creator(user_id) | SandboxCaller::User { user_id, .. } => Some(user_id),
            SandboxCaller::DeploymentToken { .. } => None,
        }
    }
}

/// What a caller wants to do with a sandbox. Ordered from least to most
/// privileged only for display; each action has its own permission set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxAction {
    /// See it, read its files, logs, jobs and events, get its preview URLs.
    Read,
    /// Change its files and its compute: write files, pause, resume,
    /// restart, extend its timeout, snapshot it. Also mint an expiring
    /// preview link, which lets someone else past its preview password.
    Write,
    /// Run commands in it (exec, detached commands, the terminal).
    Exec,
    /// Destroy it.
    Manage,
}

impl SandboxAction {
    pub const ALL: [SandboxAction; 4] = [
        SandboxAction::Read,
        SandboxAction::Write,
        SandboxAction::Exec,
        SandboxAction::Manage,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SandboxAction::Read => "read",
            SandboxAction::Write => "write",
            SandboxAction::Exec => "exec",
            SandboxAction::Manage => "manage",
        }
    }

    /// The project permissions a member needs, all of them, to perform this
    /// action on a workspace shared through that project.
    pub fn project_permissions(self) -> &'static [Permission] {
        match self {
            SandboxAction::Read => &[Permission::SandboxesRead],
            SandboxAction::Write => &[Permission::SandboxesRead, Permission::SandboxesWrite],
            SandboxAction::Exec => &[Permission::SandboxesRead, Permission::SandboxesExec],
            SandboxAction::Manage => &[
                Permission::SandboxesRead,
                Permission::SandboxesWrite,
                Permission::ProjectsWrite,
            ],
        }
    }

    /// Every action `project_permissions` (permission strings, as the
    /// project access checker returns them) allows.
    pub fn allowed_by(project_permissions: &[String]) -> Vec<SandboxAction> {
        Self::ALL
            .into_iter()
            .filter(|action| {
                action.project_permissions().iter().all(|required| {
                    let required = required.to_string();
                    project_permissions.contains(&required)
                })
            })
            .collect()
    }
}

/// How a caller reaches a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxAccess {
    /// The user acting.
    pub acting_user_id: i32,
    /// `true` when the caller is not the creator and reaches the sandbox
    /// through a team grant on its project.
    pub shared: bool,
    /// Everything the caller may do with the sandbox.
    pub allowed: Vec<SandboxAction>,
}

impl SandboxAccess {
    fn creator(user_id: i32) -> Self {
        Self {
            acting_user_id: user_id,
            shared: false,
            allowed: SandboxAction::ALL.to_vec(),
        }
    }
}

impl SandboxService {
    /// Name the creator of every workspace in `summaries` that is shared with
    /// the caller (`access.shared`), when that creator can still reach the
    /// workspace's project: the people the project's member list shows, so
    /// the name tells the caller nothing that list doesn't. A creator who
    /// lost access to the project, or whose user is gone, stays unnamed. Only
    /// the name is read, never an email address. One access check per
    /// project on the page and one query for every name. When access can't
    /// be checked, or the names can't be read, they are left out and it is
    /// logged: the listing still answers.
    pub async fn fill_owner_names(&self, summaries: &mut [SandboxSummary]) {
        // (project, creator) of each shared workspace.
        let shared_owner = |summary: &SandboxSummary| {
            summary
                .access
                .as_ref()
                .filter(|access| access.shared)
                .and(summary.project_id.zip(summary.owner_user_id))
        };
        let mut by_project: std::collections::BTreeMap<i32, Vec<i32>> =
            std::collections::BTreeMap::new();
        for (project_id, owner) in summaries.iter().filter_map(shared_owner) {
            let owners = by_project.entry(project_id).or_default();
            if !owners.contains(&owner) {
                owners.push(owner);
            }
        }
        if by_project.is_empty() {
            return;
        }
        // Nothing is shared without a checker; name nobody without one.
        let Some(checker) = self.project_access.get() else {
            return;
        };
        let mut reachable: std::collections::HashSet<(i32, i32)> = std::collections::HashSet::new();
        for (project_id, owners) in &by_project {
            match checker.users_can_access_project(owners, *project_id).await {
                Ok(access) => reachable.extend(
                    access
                        .into_iter()
                        .filter(|(_, allowed)| *allowed)
                        .map(|(owner, _)| (*project_id, owner)),
                ),
                Err(error) => {
                    tracing::warn!(
                        project_id,
                        owners = owners.len(),
                        error = %error,
                        "sandbox listing: could not check whether shared workspaces' creators \
                         can still reach their project; their names are left out"
                    );
                    return;
                }
            }
        }
        let owners: std::collections::HashSet<i32> =
            reachable.iter().map(|(_, owner)| *owner).collect();
        if owners.is_empty() {
            return;
        }
        let found: Result<Vec<(i32, String)>, sea_orm::DbErr> = users::Entity::find()
            .select_only()
            .column(users::Column::Id)
            .column(users::Column::Name)
            .filter(users::Column::Id.is_in(owners.iter().copied()))
            .filter(users::Column::DeletedAt.is_null())
            .into_tuple()
            .all(self.db.as_ref())
            .await;
        match found {
            Ok(rows) => {
                let names: HashMap<i32, String> = rows.into_iter().collect();
                for summary in summaries.iter_mut() {
                    summary.owner_name = shared_owner(summary)
                        .filter(|pair| reachable.contains(pair))
                        .and_then(|(_, owner)| names.get(&owner).cloned());
                }
            }
            Err(error) => tracing::warn!(
                owners = owners.len(),
                error = %error,
                "sandbox listing: could not read the names of shared workspaces' creators"
            ),
        }
    }
}

/// A sandbox row the caller has been authorized for.
#[derive(Debug, Clone)]
pub struct AccessibleSandbox {
    pub row: sandboxes::Model,
    pub access: SandboxAccess,
}

/// How long one shared change is remembered before the next change of the
/// same kind, by the same user, to the same sandbox is audited again. A
/// collaborator saving files or running commands produces many calls; the
/// audit log needs to show who worked in whose workspace, not every
/// keystroke. Destroying is always audited.
const SHARED_CHANGE_AUDIT_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Bound on remembered (user, sandbox, action) triples; when reached, the
/// memory is cleared, which at worst audits a change again early.
const SHARED_CHANGE_AUDIT_CAPACITY: usize = 4096;

/// When each shared change was last audited.
#[derive(Default)]
pub(super) struct SharedChangeAudits(std::sync::Mutex<HashMap<(i32, i32, SandboxAction), Instant>>);

impl SharedChangeAudits {
    /// Whether a change by `user_id` to `sandbox_id` should be audited now,
    /// and if so remember that it was.
    fn due(&self, user_id: i32, sandbox_id: i32, action: SandboxAction, now: Instant) -> bool {
        if action == SandboxAction::Manage {
            return true;
        }
        // Plain timestamps; a poisoned lock is still consistent.
        let mut audited = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (user_id, sandbox_id, action);
        if audited
            .get(&key)
            .is_some_and(|at| now.duration_since(*at) < SHARED_CHANGE_AUDIT_INTERVAL)
        {
            return false;
        }
        if audited.len() >= SHARED_CHANGE_AUDIT_CAPACITY {
            audited.clear();
        }
        audited.insert(key, now);
        true
    }
}

/// A change made to a sandbox by a project member who did not create it.
#[derive(Debug, Clone, Serialize)]
struct SharedSandboxChangeAudit {
    context: AuditContext,
    sandbox_id: String,
    owner_user_id: Option<i32>,
    project_id: Option<i32>,
    action: SandboxAction,
}

impl AuditOperation for SharedSandboxChangeAudit {
    fn operation_type(&self) -> String {
        "SANDBOX_SHARED_ACCESS".to_string()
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

impl SandboxService {
    /// Wires the audit log that records changes made to a workspace by a
    /// project member who did not create it. Set once.
    pub fn set_audit_logger(&self, audit: std::sync::Arc<dyn temps_core::AuditLogger>) {
        let _ = self.audit.set(audit);
    }

    /// Load a live (not destroyed) sandbox by public id and authorize
    /// `caller` to perform `action` on it.
    pub async fn find_accessible(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        action: SandboxAction,
    ) -> Result<AccessibleSandbox, SandboxError> {
        // A destroyed sandbox is gone for every action, so it answers "not
        // found" before the action is weighed: refusing an action on it as
        // "not granted" would point at the caller's role instead.
        let row = self.load_row(public_id_value).await?;
        if row.status == "destroyed" {
            return Err(SandboxError::NotFound {
                sandbox_id: public_id_value.to_string(),
            });
        }
        let access = self.authorize_row(&row, caller.into(), action).await?;
        Ok(AccessibleSandbox { row, access })
    }

    /// [`Self::find_accessible`] without refusing a destroyed sandbox, for
    /// reading its history only. Nothing that acts on a sandbox may use this.
    pub(crate) async fn find_accessible_history(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        action: SandboxAction,
    ) -> Result<AccessibleSandbox, SandboxError> {
        let row = self.load_row(public_id_value).await?;
        let access = self.authorize_row(&row, caller.into(), action).await?;
        Ok(AccessibleSandbox { row, access })
    }

    async fn load_row(&self, public_id_value: &str) -> Result<sandboxes::Model, SandboxError> {
        let not_found = || SandboxError::NotFound {
            sandbox_id: public_id_value.to_string(),
        };
        if !public_id::is_valid(public_id_value) {
            return Err(not_found());
        }
        sandboxes::Entity::find()
            .filter(sandboxes::Column::PublicId.eq(public_id_value))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(not_found)
    }

    /// Resolves once `caller` may no longer `action` the sandbox, with the
    /// error a new request would get, checking every `every`. For a stream
    /// opened by someone the workspace is shared with (a log tail, a
    /// terminal): the grant was checked when it opened, and revoking it, or
    /// the check failing, must end it rather than wait for the client to
    /// disconnect. Never resolves for the sandbox's creator, whose access
    /// no grant gives or takes away; the stream ends with the sandbox.
    pub async fn access_ended(
        &self,
        public_id_value: &str,
        caller: SandboxCaller,
        action: SandboxAction,
        every: Duration,
    ) -> SandboxError {
        loop {
            tokio::time::sleep(every).await;
            match self.find_accessible(public_id_value, caller, action).await {
                Ok(found) if !found.access.shared => {
                    return std::future::pending().await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::info!(
                        sandbox_id = public_id_value,
                        user_id = ?caller.user_id(),
                        action = action.as_str(),
                        error = %error,
                        "sandbox access: ending an open stream, the caller's access ended"
                    );
                    return error;
                }
            }
        }
    }

    /// Decide whether `caller` may perform `action` on `row`.
    pub(crate) async fn authorize_row(
        &self,
        row: &sandboxes::Model,
        caller: SandboxCaller,
        action: SandboxAction,
    ) -> Result<SandboxAccess, SandboxError> {
        let not_found = || SandboxError::NotFound {
            sandbox_id: row.public_id.clone(),
        };
        let (user_id, credential_project) = match caller {
            SandboxCaller::DeploymentToken { project_id } => {
                tracing::debug!(
                    sandbox_id = %row.public_id,
                    token_project_id = ?project_id,
                    "sandbox access: deployment tokens never reach sandboxes"
                );
                return Err(not_found());
            }
            SandboxCaller::Creator(user_id) => {
                return if row.user_id == Some(user_id) {
                    Ok(SandboxAccess::creator(user_id))
                } else {
                    Err(not_found())
                };
            }
            SandboxCaller::User {
                user_id,
                credential_project,
            } => (user_id, credential_project),
        };
        if row.user_id == Some(user_id) {
            return Ok(SandboxAccess::creator(user_id));
        }
        let Some(project_id) = row.project_shared_workspace() else {
            return Err(not_found());
        };
        if credential_project.is_some_and(|scoped| scoped != project_id) {
            return Err(not_found());
        }
        let allowed = self.shared_actions(user_id, project_id, row).await?;
        if !allowed.contains(&SandboxAction::Read) {
            return Err(not_found());
        }
        if !allowed.contains(&action) {
            let required = action
                .project_permissions()
                .iter()
                .map(Permission::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(SandboxError::ActionNotGranted {
                sandbox_id: row.public_id.clone(),
                project_id,
                action: action.as_str(),
                required,
            });
        }
        if action != SandboxAction::Read {
            self.audit_shared_change(row, user_id, action).await;
        }
        Ok(SandboxAccess {
            acting_user_id: user_id,
            shared: true,
            allowed,
        })
    }

    /// What `user_id` may do with workspaces of `project_id` through the
    /// project's explicit team grants. Empty when the project has no grants
    /// (it is then not shared at all), when no project access checker is
    /// registered, or when the user holds nothing there.
    async fn shared_actions(
        &self,
        user_id: i32,
        project_id: i32,
        row: &sandboxes::Model,
    ) -> Result<Vec<SandboxAction>, SandboxError> {
        let Some(checker) = self.project_access.get() else {
            return Ok(Vec::new());
        };
        match checker
            .effective_project_permissions(user_id, project_id)
            .await
        {
            Ok(Some(permissions)) => Ok(SandboxAction::allowed_by(&permissions)),
            // No grants on the project: the teams checker calls that
            // unrestricted, which for a workspace must not mean "everyone".
            Ok(None) => Ok(Vec::new()),
            Err(error) => {
                tracing::error!(
                    sandbox_id = %row.public_id,
                    project_id,
                    user_id,
                    error = %error,
                    "sandbox access: project permission check failed, refusing"
                );
                Err(SandboxError::AccessCheckFailed {
                    sandbox_id: row.public_id.clone(),
                    project_id,
                    reason: error.to_string(),
                })
            }
        }
    }

    /// For listings: the projects whose workspaces `user_id` may read
    /// through an explicit grant, among `candidates`, with what they allow.
    pub(super) async fn shared_actions_by_project(
        &self,
        user_id: i32,
        candidates: &[i32],
    ) -> Result<HashMap<i32, Vec<SandboxAction>>, SandboxError> {
        let Some(checker) = self.project_access.get() else {
            return Ok(HashMap::new());
        };
        if candidates.is_empty() {
            return Ok(HashMap::new());
        }
        let permissions = checker
            .effective_project_permissions_batch(user_id, candidates)
            .await
            .map_err(|error| {
                tracing::error!(
                    user_id,
                    projects = candidates.len(),
                    error = %error,
                    "sandbox listing: project permission check failed, refusing"
                );
                // The checker's own error stays in the log above: it may
                // name internals the caller has no business seeing.
                SandboxError::Unavailable {
                    reason: format!(
                        "could not check user {user_id}'s access to the projects of shared \
                         workspaces; try again"
                    ),
                }
            })?;
        Ok(permissions
            .into_iter()
            .filter_map(|(project_id, permissions)| {
                let allowed = SandboxAction::allowed_by(&permissions?);
                allowed
                    .contains(&SandboxAction::Read)
                    .then_some((project_id, allowed))
            })
            .collect())
    }

    async fn audit_shared_change(
        &self,
        row: &sandboxes::Model,
        user_id: i32,
        action: SandboxAction,
    ) {
        let Some(audit) = self.audit.get() else {
            return;
        };
        if !self
            .shared_change_audits
            .due(user_id, row.id, action, Instant::now())
        {
            return;
        }
        let event = SharedSandboxChangeAudit {
            context: AuditContext {
                user_id,
                ip_address: None,
                user_agent: String::new(),
            },
            sandbox_id: row.public_id.clone(),
            owner_user_id: row.user_id,
            project_id: row.project_id,
            action,
        };
        // A failed audit write must not fail the user's operation.
        if let Err(error) = audit.create_audit_log(&event).await {
            tracing::error!(
                sandbox_id = %row.public_id,
                user_id,
                action = action.as_str(),
                error = %error,
                "sandbox access: failed to audit a shared workspace change"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::*;
    use crate::services::sandbox_service::tests::preview_test_service_with_db;

    const CREATOR: i32 = 1;
    const MEMBER: i32 = 2;
    const PROJECT: i32 = 3;
    const UNGRANTED_PROJECT: i32 = 4;
    const PUBLIC_ID: &str = "sbx_0123456789abcdef";

    fn perms(list: &[&str]) -> Option<Vec<String>> {
        Some(list.iter().map(|p| p.to_string()).collect())
    }

    /// The permission strings the fixed team roles give in a project
    /// (`temps-teams`' `fixed_role_permissions`), cut down to what decides
    /// sandbox access.
    fn viewer() -> Option<Vec<String>> {
        perms(&["projects:read", "sandboxes:read"])
    }
    fn deployer() -> Option<Vec<String>> {
        perms(&[
            "projects:read",
            "sandboxes:read",
            "sandboxes:write",
            "sandboxes:exec",
        ])
    }
    fn project_admin() -> Option<Vec<String>> {
        perms(&[
            "projects:read",
            "projects:write",
            "sandboxes:read",
            "sandboxes:write",
            "sandboxes:exec",
        ])
    }

    /// A teams checker with fixed answers. A `(user, project)` pair it does
    /// not know answers `None`, which is what a project with no grants gives.
    #[derive(Default)]
    struct Grants {
        permissions: HashMap<(i32, i32), Option<Vec<String>>>,
        fail: bool,
    }

    impl Grants {
        fn with(user_id: i32, project_id: i32, permissions: Option<Vec<String>>) -> Self {
            let mut grants = Self::default();
            grants
                .permissions
                .insert((user_id, project_id), permissions);
            grants
        }
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for Grants {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(true)
        }

        async fn effective_project_permissions(
            &self,
            user_id: i32,
            project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            if self.fail {
                return Err(format!("membership of user {user_id} unavailable").into());
            }
            Ok(self
                .permissions
                .get(&(user_id, project_id))
                .cloned()
                .flatten())
        }
    }

    #[derive(Default)]
    struct RecordedAudits(Mutex<Vec<(String, Option<i32>, serde_json::Value)>>);

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordedAudits {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let body = serde_json::from_str(&operation.serialize()?).unwrap_or_default();
            self.0.lock().expect("audit lock").push((
                operation.operation_type(),
                operation.user_id(),
                body,
            ));
            Ok(())
        }
    }

    impl RecordedAudits {
        fn entries(&self) -> Vec<(String, Option<i32>, serde_json::Value)> {
            self.0.lock().expect("audit lock").clone()
        }
    }

    fn workspace() -> sandboxes::Model {
        let now = chrono::Utc::now();
        sandboxes::Model {
            id: 7,
            node_id: None,
            public_id: PUBLIC_ID.to_string(),
            user_id: Some(CREATOR),
            agent_run_id: None,
            name: "shared-app".into(),
            status: "running".into(),
            image: None,
            work_dir: "/workspace".into(),
            timeout_secs: 3600,
            metadata: None,
            backend: None,
            created_at: now,
            last_activity_at: now,
            expires_at: now + chrono::Duration::seconds(3600),
            preview_password_hash: None,
            preview_password_hint: None,
            preview_access: Default::default(),
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
            egress_policy: Default::default(),
            egress_recording: false,
            lifecycle: "workspace".to_string(),
            project_id: Some(PROJECT),
            source_repo_url: None,
        }
    }

    fn service_with(
        rows: Vec<Vec<sandboxes::Model>>,
        grants: Option<Grants>,
    ) -> (SandboxService, Arc<RecordedAudits>) {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(rows)
                .into_connection(),
        );
        let service = preview_test_service_with_db(db);
        if let Some(grants) = grants {
            service.set_project_access(Arc::new(grants));
        }
        let audits = Arc::new(RecordedAudits::default());
        service.set_audit_logger(audits.clone());
        (service, audits)
    }

    fn member() -> SandboxCaller {
        SandboxCaller::User {
            user_id: MEMBER,
            credential_project: None,
        }
    }

    async fn authorize(
        service: &SandboxService,
        row: &sandboxes::Model,
        caller: SandboxCaller,
        action: SandboxAction,
    ) -> Result<SandboxAccess, SandboxError> {
        service.authorize_row(row, caller, action).await
    }

    fn assert_not_found(result: Result<SandboxAccess, SandboxError>) {
        match result {
            Err(SandboxError::NotFound { sandbox_id }) => assert_eq!(sandbox_id, PUBLIC_ID),
            other => panic!("expected NotFound for {PUBLIC_ID}, got {other:?}"),
        }
    }

    fn assert_not_granted(result: Result<SandboxAccess, SandboxError>, action: &str) {
        match result {
            Err(SandboxError::ActionNotGranted {
                sandbox_id,
                project_id,
                action: refused,
                ..
            }) => {
                assert_eq!(sandbox_id, PUBLIC_ID);
                assert_eq!(project_id, PROJECT);
                assert_eq!(refused, action);
            }
            other => panic!("expected ActionNotGranted({action}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_creator_keeps_every_action_with_or_without_grants() {
        let (service, audits) = service_with(Vec::new(), Some(Grants::default()));
        for caller in [
            SandboxCaller::Creator(CREATOR),
            SandboxCaller::User {
                user_id: CREATOR,
                credential_project: None,
            },
        ] {
            for action in SandboxAction::ALL {
                let access = authorize(&service, &workspace(), caller, action)
                    .await
                    .expect("the creator may do anything");
                assert!(!access.shared);
                assert_eq!(access.acting_user_id, CREATOR);
                assert_eq!(access.allowed, SandboxAction::ALL.to_vec());
            }
        }
        assert!(
            audits.entries().is_empty(),
            "the creator's own changes are not shared-access audits"
        );
    }

    #[tokio::test]
    async fn a_viewer_reads_but_cannot_write_exec_or_destroy() {
        let (service, _) = service_with(Vec::new(), Some(Grants::with(MEMBER, PROJECT, viewer())));
        let access = authorize(&service, &workspace(), member(), SandboxAction::Read)
            .await
            .expect("a viewer reads the workspace");
        assert!(access.shared);
        assert_eq!(access.acting_user_id, MEMBER);
        assert_eq!(access.allowed, vec![SandboxAction::Read]);
        assert_not_granted(
            authorize(&service, &workspace(), member(), SandboxAction::Write).await,
            "write",
        );
        assert_not_granted(
            authorize(&service, &workspace(), member(), SandboxAction::Exec).await,
            "exec",
        );
        assert_not_granted(
            authorize(&service, &workspace(), member(), SandboxAction::Manage).await,
            "manage",
        );
    }

    #[tokio::test]
    async fn a_deployer_writes_and_execs_but_cannot_destroy() {
        let (service, _) =
            service_with(Vec::new(), Some(Grants::with(MEMBER, PROJECT, deployer())));
        for action in [
            SandboxAction::Read,
            SandboxAction::Write,
            SandboxAction::Exec,
        ] {
            let access = authorize(&service, &workspace(), member(), action)
                .await
                .expect("a deployer works in the workspace");
            assert!(access.shared);
        }
        assert_not_granted(
            authorize(&service, &workspace(), member(), SandboxAction::Manage).await,
            "manage",
        );
    }

    #[tokio::test]
    async fn a_project_admin_or_owner_may_destroy() {
        let (service, _) = service_with(
            Vec::new(),
            Some(Grants::with(MEMBER, PROJECT, project_admin())),
        );
        let access = authorize(&service, &workspace(), member(), SandboxAction::Manage)
            .await
            .expect("a project admin destroys a shared workspace");
        assert!(access.shared);
        assert_eq!(access.allowed, SandboxAction::ALL.to_vec());
    }

    #[tokio::test]
    async fn a_user_without_a_grant_gets_not_found() {
        // The project has grants, but none of them reaches this user.
        let (service, _) = service_with(
            Vec::new(),
            Some(Grants::with(MEMBER, PROJECT, Some(Vec::new()))),
        );
        for action in SandboxAction::ALL {
            assert_not_found(authorize(&service, &workspace(), member(), action).await);
        }
    }

    #[tokio::test]
    async fn a_project_with_zero_grants_stays_creator_only() {
        // `None` is the teams checker's "no grants on this project", which it
        // treats as open to everyone. For a workspace it must not be.
        let (service, _) = service_with(Vec::new(), Some(Grants::with(MEMBER, PROJECT, None)));
        assert_not_found(authorize(&service, &workspace(), member(), SandboxAction::Read).await);
        // And with no checker registered at all (no teams plugin).
        let (service, _) = service_with(Vec::new(), None);
        assert_not_found(authorize(&service, &workspace(), member(), SandboxAction::Read).await);
    }

    #[tokio::test]
    async fn sandboxes_that_are_not_project_workspaces_stay_creator_only() {
        let (service, _) = service_with(
            Vec::new(),
            Some(Grants::with(MEMBER, PROJECT, project_admin())),
        );
        let unattached = sandboxes::Model {
            project_id: None,
            ..workspace()
        };
        let ephemeral = sandboxes::Model {
            lifecycle: "ephemeral".into(),
            ..workspace()
        };
        let agent_run = sandboxes::Model {
            agent_run_id: Some(11),
            ..workspace()
        };
        let application = sandboxes::Model {
            name: format!("{}app_1", sandboxes::APPLICATION_WORKSPACE_NAME_PREFIX),
            ..workspace()
        };
        for row in [unattached, ephemeral, agent_run, application] {
            assert_not_found(authorize(&service, &row, member(), SandboxAction::Read).await);
        }
    }

    #[tokio::test]
    async fn a_deployment_token_is_refused_even_for_its_own_project() {
        let (service, _) = service_with(
            Vec::new(),
            Some(Grants::with(MEMBER, PROJECT, project_admin())),
        );
        for project_id in [Some(PROJECT), Some(UNGRANTED_PROJECT), None] {
            assert_not_found(
                authorize(
                    &service,
                    &workspace(),
                    SandboxCaller::DeploymentToken { project_id },
                    SandboxAction::Read,
                )
                .await,
            );
        }
    }

    #[tokio::test]
    async fn internal_callers_stay_creator_only() {
        // A bare user id is what every internal caller passes; it never
        // reaches a workspace through a grant.
        let (service, _) = service_with(
            Vec::new(),
            Some(Grants::with(MEMBER, PROJECT, project_admin())),
        );
        assert_not_found(
            authorize(&service, &workspace(), MEMBER.into(), SandboxAction::Read).await,
        );
    }

    #[tokio::test]
    async fn a_credential_scoped_to_another_project_does_not_reach_the_workspace() {
        let (service, _) = service_with(
            Vec::new(),
            Some(Grants::with(MEMBER, PROJECT, project_admin())),
        );
        let scoped_elsewhere = SandboxCaller::User {
            user_id: MEMBER,
            credential_project: Some(UNGRANTED_PROJECT),
        };
        assert_not_found(
            authorize(
                &service,
                &workspace(),
                scoped_elsewhere,
                SandboxAction::Read,
            )
            .await,
        );
        let scoped_here = SandboxCaller::User {
            user_id: MEMBER,
            credential_project: Some(PROJECT),
        };
        assert!(
            authorize(&service, &workspace(), scoped_here, SandboxAction::Read)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_failed_permission_check_refuses() {
        let grants = Grants {
            fail: true,
            ..Grants::default()
        };
        let (service, _) = service_with(Vec::new(), Some(grants));
        match authorize(&service, &workspace(), member(), SandboxAction::Read).await {
            Err(SandboxError::AccessCheckFailed {
                sandbox_id,
                project_id,
                reason,
            }) => {
                assert_eq!(sandbox_id, PUBLIC_ID);
                assert_eq!(project_id, PROJECT);
                assert!(reason.contains("user 2"), "{reason}");
            }
            other => panic!("expected AccessCheckFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn shared_changes_are_audited_with_the_acting_user() {
        let (service, audits) = service_with(
            Vec::new(),
            Some(Grants::with(MEMBER, PROJECT, project_admin())),
        );
        // Reads are not changes.
        authorize(&service, &workspace(), member(), SandboxAction::Read)
            .await
            .expect("read");
        assert!(audits.entries().is_empty());

        // A write is audited once per interval, a destroy every time.
        for _ in 0..3 {
            authorize(&service, &workspace(), member(), SandboxAction::Write)
                .await
                .expect("write");
        }
        authorize(&service, &workspace(), member(), SandboxAction::Manage)
            .await
            .expect("manage");
        authorize(&service, &workspace(), member(), SandboxAction::Manage)
            .await
            .expect("manage");
        let entries = audits.entries();
        let actions: Vec<_> = entries
            .iter()
            .map(|(_, _, body)| body["action"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(actions, ["write", "manage", "manage"]);
        for (operation, user_id, body) in &entries {
            assert_eq!(operation, "SANDBOX_SHARED_ACCESS");
            assert_eq!(*user_id, Some(MEMBER), "audited as the acting user");
            assert_eq!(body["owner_user_id"], CREATOR);
            assert_eq!(body["project_id"], PROJECT);
            assert_eq!(body["sandbox_id"], PUBLIC_ID);
        }
    }

    #[test]
    fn the_audit_interval_is_per_user_sandbox_and_action() {
        let audits = SharedChangeAudits::default();
        let now = Instant::now();
        assert!(audits.due(2, 7, SandboxAction::Write, now));
        assert!(!audits.due(2, 7, SandboxAction::Write, now));
        assert!(audits.due(2, 7, SandboxAction::Exec, now));
        assert!(audits.due(3, 7, SandboxAction::Write, now));
        assert!(audits.due(2, 8, SandboxAction::Write, now));
        let later = now + SHARED_CHANGE_AUDIT_INTERVAL;
        assert!(audits.due(2, 7, SandboxAction::Write, later));
    }

    #[tokio::test]
    async fn find_accessible_hides_a_destroyed_workspace_but_history_reads_it() {
        let destroyed = sandboxes::Model {
            status: "destroyed".into(),
            ..workspace()
        };
        let (service, _) = service_with(
            vec![vec![destroyed.clone()], vec![destroyed]],
            Some(Grants::with(MEMBER, PROJECT, viewer())),
        );
        match service
            .find_accessible(PUBLIC_ID, member(), SandboxAction::Read)
            .await
        {
            Err(SandboxError::NotFound { sandbox_id }) => assert_eq!(sandbox_id, PUBLIC_ID),
            other => panic!("expected NotFound, got {other:?}"),
        }
        let history = service
            .find_accessible_history(PUBLIC_ID, member(), SandboxAction::Read)
            .await
            .expect("its events stay readable");
        assert!(history.access.shared);
    }

    #[tokio::test]
    async fn find_by_public_id_stays_creator_only() {
        let (service, _) = service_with(
            vec![vec![workspace()]],
            Some(Grants::with(MEMBER, PROJECT, project_admin())),
        );
        match service.find_by_public_id(PUBLIC_ID, MEMBER).await {
            Err(SandboxError::NotFound { sandbox_id }) => assert_eq!(sandbox_id, PUBLIC_ID),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    fn row_values(row: &[(&str, sea_orm::Value)]) -> BTreeMap<String, sea_orm::Value> {
        row.iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    fn summary_of(row: &sandboxes::Model, access: Option<SandboxAccess>) -> SandboxSummary {
        let mut summary = SandboxSummary::from(row);
        summary.access = access;
        summary
    }

    /// Which creators can still reach which project; `fail` makes every
    /// check fail.
    #[derive(Default)]
    struct Reaches {
        allowed: std::collections::HashSet<(i32, i32)>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for Reaches {
        async fn user_can_access_project(
            &self,
            user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            if self.fail {
                return Err(format!("membership of project {project_id} unavailable").into());
            }
            Ok(self.allowed.contains(&(user_id, project_id)))
        }
    }

    fn shared_with_member() -> SandboxAccess {
        SandboxAccess {
            acting_user_id: MEMBER,
            shared: true,
            allowed: vec![SandboxAction::Read],
        }
    }

    fn created_by(owner: i32) -> sandboxes::Model {
        sandboxes::Model {
            user_id: Some(owner),
            ..workspace()
        }
    }

    fn named(rows: &[(i32, &str)]) -> Vec<BTreeMap<String, sea_orm::Value>> {
        rows.iter()
            .map(|(id, name)| {
                row_values(&[
                    ("id", sea_orm::Value::Int(Some(*id))),
                    (
                        "name",
                        sea_orm::Value::String(Some(Box::new(name.to_string()))),
                    ),
                ])
            })
            .collect()
    }

    fn transaction_log(service: SandboxService, db: Arc<sea_orm::DatabaseConnection>) -> String {
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("only reference")
            .into_transaction_log();
        format!("{log:?}")
    }

    #[tokio::test]
    async fn a_shared_workspace_names_only_a_creator_who_still_reaches_its_project() {
        let other_creator = 7;
        let gone_creator = 9;
        let former_member = 10;
        let mut summaries = [
            // The caller's own.
            summary_of(&created_by(MEMBER), Some(SandboxAccess::creator(MEMBER))),
            // Two shared by the same creator, one by another.
            summary_of(&workspace(), Some(shared_with_member())),
            summary_of(&workspace(), Some(shared_with_member())),
            summary_of(&created_by(other_creator), Some(shared_with_member())),
            // A creator whose user is gone, and one who lost the project.
            summary_of(&created_by(gone_creator), Some(shared_with_member())),
            summary_of(&created_by(former_member), Some(shared_with_member())),
            // Built without a caller.
            summary_of(&workspace(), None),
        ];
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([named(&[(CREATOR, "Ana Ruiz"), (other_creator, "Ben Ode")])])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        service.set_project_access(Arc::new(Reaches {
            allowed: [CREATOR, other_creator, gone_creator]
                .into_iter()
                .map(|owner| (owner, PROJECT))
                .collect(),
            fail: false,
        }));
        service.fill_owner_names(&mut summaries).await;

        let names: Vec<Option<&str>> = summaries
            .iter()
            .map(|summary| summary.owner_name.as_deref())
            .collect();
        assert_eq!(
            names,
            vec![
                None,
                Some("Ana Ruiz"),
                Some("Ana Ruiz"),
                Some("Ben Ode"),
                None,
                None,
                None
            ]
        );
        let sql = transaction_log(service, db);
        assert_eq!(
            sql.matches("SELECT").count(),
            1,
            "one read for the whole page: {sql}"
        );
        assert!(sql.contains("FROM \\\"users\\\""), "{sql}");
        assert!(sql.contains("deleted_at\\\" IS NULL"), "{sql}");
        assert!(!sql.contains("email"), "only names are read: {sql}");
        assert!(
            !sql.contains(&format!("Int(Some({former_member}))")),
            "a creator who lost the project is not even looked up: {sql}"
        );
    }

    #[tokio::test]
    async fn without_a_shared_workspace_no_name_is_read() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = preview_test_service_with_db(db.clone());
        service.set_project_access(Arc::new(Reaches::default()));
        let mut summaries = [
            summary_of(&workspace(), Some(SandboxAccess::creator(CREATOR))),
            summary_of(&workspace(), None),
        ];
        service.fill_owner_names(&mut summaries).await;
        assert!(summaries.iter().all(|summary| summary.owner_name.is_none()));
        assert_eq!(transaction_log(service, db), "[]");
    }

    #[tokio::test]
    async fn when_access_cannot_be_checked_no_name_is_read_or_given() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = preview_test_service_with_db(db.clone());
        service.set_project_access(Arc::new(Reaches {
            fail: true,
            ..Reaches::default()
        }));
        let mut summaries = [summary_of(&workspace(), Some(shared_with_member()))];
        service.fill_owner_names(&mut summaries).await;
        assert_eq!(summaries[0].owner_name, None);
        assert_eq!(transaction_log(service, db), "[]");
    }

    #[tokio::test]
    async fn without_an_access_checker_nobody_is_named() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = preview_test_service_with_db(db.clone());
        let mut summaries = [summary_of(&workspace(), Some(shared_with_member()))];
        service.fill_owner_names(&mut summaries).await;
        assert_eq!(summaries[0].owner_name, None);
        assert_eq!(transaction_log(service, db), "[]");
    }

    #[tokio::test]
    async fn a_failed_read_of_the_names_leaves_them_out_and_the_listing_answers() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        service.set_project_access(Arc::new(Reaches {
            allowed: [(CREATOR, PROJECT)].into_iter().collect(),
            fail: false,
        }));
        let mut summaries = [
            summary_of(&workspace(), Some(shared_with_member())),
            summary_of(&created_by(MEMBER), Some(SandboxAccess::creator(MEMBER))),
        ];
        service.fill_owner_names(&mut summaries).await;
        assert!(summaries.iter().all(|summary| summary.owner_name.is_none()));
        assert_eq!(
            summaries[0].owner_user_id,
            Some(CREATOR),
            "the rest is untouched"
        );
    }

    #[tokio::test]
    async fn the_listing_adds_shared_workspaces_marked_with_owner_and_access() {
        let own = sandboxes::Model {
            id: 8,
            public_id: "sbx_00000000000000aa".into(),
            user_id: Some(MEMBER),
            project_id: None,
            lifecycle: "ephemeral".into(),
            ..workspace()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Projects with someone else's workspaces.
                .append_query_results([vec![
                    row_values(&[("project_id", sea_orm::Value::Int(Some(PROJECT)))]),
                    row_values(&[("project_id", sea_orm::Value::Int(Some(UNGRANTED_PROJECT)))]),
                ]])
                // The page's total.
                .append_query_results([vec![row_values(&[(
                    "num_items",
                    sea_orm::Value::BigInt(Some(2)),
                )])]])
                // The page.
                .append_query_results([vec![own.clone(), workspace()]])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        service.set_project_access(Arc::new(Grants::with(MEMBER, PROJECT, deployer())));

        let (items, total) = service
            .list_for_user(member(), None, None, None, None)
            .await
            .expect("list");
        assert_eq!(total, 2);
        let own_item = &items[0];
        assert_eq!(own_item.owner_user_id, Some(MEMBER));
        let own_access = own_item.access.as_ref().expect("access");
        assert!(!own_access.shared);
        let shared_item = &items[1];
        assert_eq!(shared_item.public_id, PUBLIC_ID);
        assert_eq!(shared_item.owner_user_id, Some(CREATOR));
        let shared_access = shared_item.access.as_ref().expect("access");
        assert!(shared_access.shared);
        assert_eq!(
            shared_access.allowed,
            vec![
                SandboxAction::Read,
                SandboxAction::Write,
                SandboxAction::Exec
            ]
        );

        // Only the granted project's workspaces join the caller's own rows.
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("only the test holds the connection")
            .into_transaction_log();
        let page = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.contains("ORDER BY"))
            .expect("the page query");
        assert!(
            page.contains(r#""sandboxes"."project_id" IN (3)"#),
            "{page}"
        );
        assert!(page.contains(r#""sandboxes"."user_id" = 2 OR"#), "{page}");
    }

    /// A key confined to project 4 that filters the listing by project 3,
    /// where its user does hold a grant: nothing of project 3 is shared
    /// with that key, and the shared projects are not even looked up.
    #[tokio::test]
    async fn a_scoped_key_filtering_another_project_lists_no_shared_workspaces() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row_values(&[(
                    "num_items",
                    sea_orm::Value::BigInt(Some(0)),
                )])]])
                .append_query_results([Vec::<sandboxes::Model>::new()])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        service.set_project_access(Arc::new(Grants::with(MEMBER, PROJECT, deployer())));
        let scoped_elsewhere = SandboxCaller::User {
            user_id: MEMBER,
            credential_project: Some(UNGRANTED_PROJECT),
        };
        let (items, total) = service
            .list_for_user(scoped_elsewhere, None, None, None, Some(PROJECT))
            .await
            .expect("list");
        assert!(items.is_empty());
        assert_eq!(total, 0);
        drop(service);
        let statements: Vec<String> = Arc::try_unwrap(db)
            .expect("only the test holds the connection")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .collect();
        assert_eq!(statements.len(), 2, "count and page only: {statements:?}");
        assert!(
            statements
                .iter()
                .all(|sql| !sql.contains("DISTINCT")
                    && !sql.contains(r#""sandboxes"."user_id" <> 2"#)),
            "no shared rows may be reachable: {statements:?}"
        );
    }

    #[tokio::test]
    async fn a_creator_only_listing_never_asks_about_projects() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row_values(&[(
                    "num_items",
                    sea_orm::Value::BigInt(Some(0)),
                )])]])
                .append_query_results([Vec::<sandboxes::Model>::new()])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        service.set_project_access(Arc::new(Grants::with(MEMBER, PROJECT, deployer())));
        let (items, total) = service
            .list_for_user(MEMBER, None, None, None, None)
            .await
            .expect("list");
        assert!(items.is_empty());
        assert_eq!(total, 0);
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("only the test holds the connection")
            .into_transaction_log();
        let statements: Vec<String> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .collect();
        assert_eq!(statements.len(), 2, "count and page only: {statements:?}");
        assert!(
            !statements.iter().any(|sql| sql.contains("DISTINCT")),
            "{statements:?}"
        );
    }

    /// A checker whose grant is revoked after `granted_answers` answers.
    struct RevokedAfter {
        granted_answers: usize,
        answered: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for RevokedAfter {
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
            let answered = self
                .answered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(if answered < self.granted_answers {
                viewer()
            } else {
                Some(Vec::new())
            })
        }
    }

    #[tokio::test]
    async fn a_destroyed_workspace_is_not_found_even_for_an_action_the_viewer_lacks() {
        let destroyed = sandboxes::Model {
            status: "destroyed".into(),
            ..workspace()
        };
        let (service, _) = service_with(
            vec![vec![destroyed]],
            Some(Grants::with(MEMBER, PROJECT, viewer())),
        );
        match service
            .find_accessible(PUBLIC_ID, member(), SandboxAction::Write)
            .await
        {
            Err(SandboxError::NotFound { sandbox_id }) => assert_eq!(sandbox_id, PUBLIC_ID),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_open_stream_ends_once_the_members_grant_is_revoked() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![workspace()], vec![workspace()]])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db);
        service.set_project_access(Arc::new(RevokedAfter {
            granted_answers: 1,
            answered: Default::default(),
        }));
        let ended = tokio::time::timeout(
            Duration::from_secs(5),
            service.access_ended(
                PUBLIC_ID,
                member(),
                SandboxAction::Read,
                Duration::from_millis(1),
            ),
        )
        .await
        .expect("the stream must end once the grant is gone");
        match ended {
            SandboxError::NotFound { sandbox_id } => assert_eq!(sandbox_id, PUBLIC_ID),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_creators_stream_is_never_ended_by_a_grant_check() {
        // One row: after the first re-check confirms the creator, nothing
        // else is read (a second read would fail on the empty mock).
        let (service, _) = service_with(vec![vec![workspace()]], Some(Grants::default()));
        let creator = SandboxCaller::User {
            user_id: CREATOR,
            credential_project: None,
        };
        let outcome = tokio::time::timeout(
            Duration::from_millis(100),
            service.access_ended(
                PUBLIC_ID,
                creator,
                SandboxAction::Exec,
                Duration::from_millis(1),
            ),
        )
        .await;
        assert!(outcome.is_err(), "the creator's stream ended: {outcome:?}");
    }

    #[tokio::test]
    async fn a_viewer_may_not_mint_a_preview_link_for_others() {
        let protected = sandboxes::Model {
            preview_access: temps_entities::ingress_mode::SandboxPreviewAccess::Password,
            preview_password_hash: Some("stored-password-hash".into()),
            ..workspace()
        };
        let (service, audits) = service_with(
            vec![vec![protected]],
            Some(Grants::with(MEMBER, PROJECT, viewer())),
        );
        let refused = service
            .preview_share_link(PUBLIC_ID, member(), 3000, "/", Duration::from_secs(60))
            .await
            .map(|_| ());
        match refused {
            Err(SandboxError::ActionNotGranted { action, .. }) => assert_eq!(action, "write"),
            other => panic!("expected ActionNotGranted(write), got {other:?}"),
        }
        assert!(audits.entries().is_empty());
    }

    #[tokio::test]
    async fn a_failed_listing_check_keeps_the_checkers_error_out_of_the_reply() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row_values(&[(
                    "project_id",
                    sea_orm::Value::Int(Some(PROJECT)),
                )])]])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db);
        service.set_project_access(Arc::new(Grants {
            fail: true,
            ..Grants::default()
        }));
        match service
            .list_for_user(member(), None, None, None, None)
            .await
        {
            Err(error @ SandboxError::Unavailable { .. }) => {
                let text = error.to_string();
                assert!(!text.contains("membership"), "{text}");
                assert!(text.contains("user 2"), "{text}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }
}
