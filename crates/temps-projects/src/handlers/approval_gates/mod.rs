// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the project handlers tell a second person about a change that waits
//! for their approval (ADR-136).
//!
//! Each function is the handler's gate for one action: it asks the policy,
//! and when the policy wants a second person it records the request with a
//! description built here. Descriptions name things (a repository, a branch,
//! which checks are turned off, how many variables); they never carry a
//! variable's value or a credential.

use temps_auth::{ApprovalGate, ApprovalSubmission, AuthContext, Permission};
use temps_core::problemdetails::Problem;
use temps_core::{
    ApprovalDetail, ApprovedChange, ReplayableRequest, RequestMetadata, SensitiveAction,
};
use temps_entities::compose_security::ComposeSecurityPolicy;
use temps_entities::source_type::SourceType;

use super::types::{CreateProjectRequest, UpdateProjectSettingsRequest};

/// Who is asking, and on which request: what every gate needs.
pub(super) struct GateCall<'a> {
    pub gate: &'a ApprovalGate,
    pub auth: &'a AuthContext,
    pub metadata: &'a RequestMetadata,
    pub approved: Option<&'a ApprovedChange>,
    pub held: ReplayableRequest,
}

fn optional(value: Option<&str>) -> &str {
    value.filter(|value| !value.is_empty()).unwrap_or("(none)")
}

/// A Git URL as an approver may read it. The service refuses a URL that
/// carries credentials, but the details are built before it runs and are
/// stored and shown apart from the encrypted request: userinfo and a query
/// string are masked, and something that is not a URL is not shown at all.
fn shown_git_url(url: &str) -> String {
    match url::Url::parse(url) {
        // `token:secret@host:path` parses too, as a scheme and an opaque
        // path that would be shown whole: only a URL with a host is shown.
        Ok(mut parsed) if parsed.has_host() => {
            if !parsed.username().is_empty() {
                let _ = parsed.set_username("***");
            }
            if parsed.password().is_some() {
                let _ = parsed.set_password(Some("***"));
            }
            if parsed.query().is_some() {
                parsed.set_query(Some("***"));
            }
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Ok(_) | Err(_) => "(not a valid URL; not shown)".to_string(),
    }
}

fn connection(id: Option<i32>) -> String {
    id.map_or_else(|| "(none)".to_string(), |id| format!("#{id}"))
}

fn repository(owner: Option<&str>, name: Option<&str>) -> String {
    match (
        owner.filter(|value| !value.is_empty()),
        name.filter(|value| !value.is_empty()),
    ) {
        (Some(owner), Some(name)) => format!("{owner}/{name}"),
        (None, Some(name)) => name.to_string(),
        (Some(_), None) | (None, None) => "(none)".to_string(),
    }
}

/// `PUT /projects/{id}/compose-security`.
pub(super) async fn compose_security_policy(
    call: GateCall<'_>,
    project_id: i32,
    policy: &ComposeSecurityPolicy,
) -> Result<(), Problem> {
    call.gate
        .require(
            call.auth,
            call.metadata,
            call.approved,
            SensitiveAction::UpdateComposeSecurityPolicy { project_id },
            || {
                let disabled: Vec<String> = policy
                    .disabled_checks
                    .iter()
                    .filter_map(|check| serde_json::to_value(check).ok())
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect();
                ApprovalSubmission {
                    project_id: Some(project_id),
                    environment_id: None,
                    required_permission: Permission::ProjectsWrite,
                    summary: format!(
                        "Changing the Compose security policy of project {project_id}"
                    ),
                    details: vec![ApprovalDetail::new(
                        "Checks turned off",
                        if disabled.is_empty() {
                            "None: every check is enforced".to_string()
                        } else {
                            disabled.join(", ")
                        },
                    )],
                    // The policy body replaces the whole policy; there is
                    // nothing else on the row for it to undo.
                    precondition: None,
                    request: call.held,
                }
            },
        )
        .await
}

/// `POST /projects`.
pub(super) async fn create_project(
    call: GateCall<'_>,
    project: &CreateProjectRequest,
) -> Result<(), Problem> {
    call.gate
        .require(
            call.auth,
            call.metadata,
            call.approved,
            SensitiveAction::CreateProject,
            || {
                let mut details = vec![
                    ApprovalDetail::new("Name", project.name.as_str()),
                    ApprovalDetail::new("Source", source_label(&project.source_type)),
                    ApprovalDetail::new(
                        "Repository",
                        project
                            .git_url
                            .as_deref()
                            .filter(|url| !url.is_empty())
                            .map_or_else(
                                || {
                                    repository(
                                        project.repo_owner.as_deref(),
                                        project.repo_name.as_deref(),
                                    )
                                },
                                shown_git_url,
                            ),
                    ),
                    ApprovalDetail::new(
                        "Git connection",
                        connection(project.git_provider_connection_id),
                    ),
                    ApprovalDetail::new("Branch", optional(Some(project.main_branch.as_str()))),
                    ApprovalDetail::new("Preset", optional(Some(project.preset.as_str()))),
                    ApprovalDetail::new(
                        "Deploys on push",
                        if project.automatic_deploy.unwrap_or(false) {
                            "Yes"
                        } else {
                            "No"
                        },
                    ),
                ];
                let variables = project
                    .environment_variables
                    .as_ref()
                    .map_or(0, |variables| variables.len());
                if variables > 0 {
                    details.push(ApprovalDetail::new(
                        "Environment variables",
                        format!("{variables} (values not shown)"),
                    ));
                }
                if !project.managed_services.is_empty() {
                    details.push(ApprovalDetail::new(
                        "Managed services created",
                        project
                            .managed_services
                            .iter()
                            .map(|service| service.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                    ));
                }
                if !project.storage_service_ids.is_empty() {
                    details.push(ApprovalDetail::new(
                        "Existing services linked",
                        project
                            .storage_service_ids
                            .iter()
                            .map(i32::to_string)
                            .collect::<Vec<_>>()
                            .join(", "),
                    ));
                }
                ApprovalSubmission {
                    project_id: None,
                    environment_id: None,
                    required_permission: Permission::ProjectsCreate,
                    summary: format!("Creating project '{}'", project.name),
                    details,
                    // A creation overwrites nothing that could change while
                    // it waits.
                    precondition: None,
                    request: call.held,
                }
            },
        )
        .await
}

/// `POST /projects/from-template`.
pub(super) async fn create_project_from_template(
    call: GateCall<'_>,
    request: &super::templates::CreateProjectFromTemplateRequest,
) -> Result<(), Problem> {
    call.gate
        .require(
            call.auth,
            call.metadata,
            call.approved,
            SensitiveAction::CreateProject,
            || {
                let mut details = vec![
                    ApprovalDetail::new("Name", request.project_name.as_str()),
                    ApprovalDetail::new("Template", request.template_slug.as_str()),
                ];
                if let Some(image) = request.image.as_deref() {
                    details.push(ApprovalDetail::new("Image", image));
                }
                if let Some(repository_name) = request.repository_name.as_deref() {
                    details.push(ApprovalDetail::new(
                        "New repository",
                        repository(request.repository_owner.as_deref(), Some(repository_name)),
                    ));
                }
                if !request.environment_variables.is_empty() {
                    details.push(ApprovalDetail::new(
                        "Environment variables",
                        format!("{} (values not shown)", request.environment_variables.len()),
                    ));
                }
                ApprovalSubmission {
                    project_id: None,
                    environment_id: None,
                    required_permission: Permission::ProjectsCreate,
                    summary: format!(
                        "Creating project '{}' from template '{}'",
                        request.project_name, request.template_slug
                    ),
                    details,
                    precondition: None,
                    request: call.held,
                }
            },
        )
        .await
}

/// Where a project's code comes from, as far as a source change is
/// concerned: the kind of source, the repository, the connection it is read
/// through and the branch deployed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProjectSource {
    pub source_type: SourceType,
    pub git_provider_connection_id: Option<i32>,
    pub git_url: Option<String>,
    pub repo_owner: String,
    pub repo_name: String,
    pub branch: String,
}

impl ProjectSource {
    pub fn of(project: &crate::services::types::Project) -> Self {
        Self {
            source_type: project.source_type,
            git_provider_connection_id: project.git_provider_connection_id,
            git_url: project.git_url.clone().filter(|url| !url.is_empty()),
            repo_owner: project.repo_owner.clone().unwrap_or_default(),
            repo_name: project.repo_name.clone().unwrap_or_default(),
            branch: project.main_branch.clone(),
        }
    }

    fn repository(&self) -> String {
        self.git_url.as_deref().map_or_else(
            || {
                repository(
                    Some(self.repo_owner.as_str()),
                    Some(self.repo_name.as_str()),
                )
            },
            shown_git_url,
        )
    }
}

impl From<&ProjectSource> for crate::services::CheckedSource {
    fn from(source: &ProjectSource) -> Self {
        Self {
            source_type: source.source_type,
            git_provider_connection_id: source.git_provider_connection_id,
            git_url: source.git_url.clone(),
            repo_owner: source.repo_owner.clone(),
            repo_name: source.repo_name.clone(),
            main_branch: source.branch.clone(),
            held_state: None,
        }
    }
}

fn source_label(source_type: &SourceType) -> String {
    serde_json::to_value(source_type)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{source_type:?}"))
}

/// A change to a project's source: `PATCH /projects/{id}/source`,
/// `POST /projects/{id}/git`, `PUT /projects/{id}` and
/// `POST /projects/{id}/settings`.
///
/// Those requests carry more than the source, so the gate has to compare
/// what the request would leave with what the project has: `load_current`
/// reads the project's name and source, `wanted` says what the request
/// makes of it. Neither runs while the policy lets the action through, so
/// with approvals off the handler does exactly what it did before.
///
/// Returns the source the decision was made against, when one was read: the
/// handler hands it to the write, which refuses if the project's source is no
/// longer that once it holds the row lock. Otherwise a request let through as
/// "no change" could write back a source an approved change replaced after
/// this read.
pub(super) async fn change_project_source<L, Fut, W>(
    call: GateCall<'_>,
    project_id: i32,
    load_current: L,
    wanted: W,
) -> Result<Option<crate::services::CheckedSource>, Problem>
where
    L: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<CurrentProject, Problem>>,
    W: FnOnce(&ProjectSource) -> ProjectSource,
{
    let action = SensitiveAction::ChangeProjectSource { project_id };
    if call.approved.is_none() && call.gate.allows(call.auth, &action).await {
        return Ok(None);
    }
    let CurrentProject {
        name: project_name,
        source: current,
        state,
    } = load_current().await?;
    // A replayed approval also binds the write to the whole project it was
    // held against: the gate checks that state here, the write again under
    // its row lock.
    let checked = crate::services::CheckedSource {
        held_state: call.approved.is_some().then(|| state.clone()),
        ..crate::services::CheckedSource::from(&current)
    };
    let wanted = wanted(&current);
    if call.approved.is_none() && wanted == current {
        return Ok(Some(checked));
    }
    call.gate
        .require(call.auth, call.metadata, call.approved, action, || {
            ApprovalSubmission {
                project_id: Some(project_id),
                environment_id: None,
                required_permission: Permission::ProjectsWrite,
                summary: format!("Changing the source of project '{project_name}'"),
                details: vec![
                    ApprovalDetail::new(
                        "Source",
                        format!(
                            "{} (now {})",
                            source_label(&wanted.source_type),
                            source_label(&current.source_type)
                        ),
                    ),
                    ApprovalDetail::new(
                        "Repository",
                        format!("{} (now {})", wanted.repository(), current.repository()),
                    ),
                    ApprovalDetail::new(
                        "Branch",
                        format!(
                            "{} (now {})",
                            optional(Some(wanted.branch.as_str())),
                            optional(Some(current.branch.as_str()))
                        ),
                    ),
                    // The connection decides which Git host and credentials
                    // fetch the code, so a change of it alone is a change of
                    // source the approver has to see.
                    ApprovalDetail::new(
                        "Git connection",
                        format!(
                            "{} (now {})",
                            connection(wanted.git_provider_connection_id),
                            connection(current.git_provider_connection_id)
                        ),
                    ),
                ],
                // These requests write every setting they carry, so an
                // approval only stands for the project as it was when the
                // request was held.
                precondition: Some(state),
                request: call.held,
            }
        })
        .await?;
    Ok(Some(checked))
}

/// Refuse a save that moves a connected project to another repository or
/// connection when `granted`, the caller's permission to use Git connections,
/// refuses it. Such a save registers and deletes webhooks with the
/// connection's own credential, so writing the project is not enough.
///
/// Sending the repository a project already has is no move: clients resend
/// every field. The source that was decided from is returned, and the write
/// refuses if the project moved in between. A caller who has the permission
/// costs no read.
pub(super) async fn check_repository_move<L, Fut, W>(
    granted: Result<(), Problem>,
    load_current: L,
    wanted: W,
) -> Result<Option<crate::services::CheckedSource>, Problem>
where
    L: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<CurrentProject, Problem>>,
    W: FnOnce(&ProjectSource) -> ProjectSource,
{
    let Err(refusal) = granted else {
        return Ok(None);
    };
    let current = load_current().await?.source;
    let wanted = wanted(&current);
    let connected =
        current.git_provider_connection_id.is_some() || wanted.git_provider_connection_id.is_some();
    let moves = (
        current.git_provider_connection_id,
        &current.repo_owner,
        &current.repo_name,
    ) != (
        wanted.git_provider_connection_id,
        &wanted.repo_owner,
        &wanted.repo_name,
    );
    if connected && moves {
        return Err(refusal);
    }
    Ok(Some(crate::services::CheckedSource::from(&current)))
}

/// Whether `POST /projects/{id}/settings` asks [`change_project_source`],
/// which reads the project's source when the policy wants a second person
/// and hands it to the write; the write refuses under its row lock if the
/// source changed in between (ADR-136 D5). That is a save naming a
/// repository, a connection or a branch, which may be a change of source; a
/// save setting the preview environments toggle, which decides what a branch
/// push runs and so must apply to the source it was read with; and a
/// replayed approval. With approvals off the gate answers before the project is
/// read, so such a save behaves as it did before.
pub(super) fn settings_save_checks_source(
    settings: &UpdateProjectSettingsRequest,
    approved: bool,
) -> bool {
    settings.git_provider_connection_id.is_some()
        || settings.main_branch.is_some()
        || settings.repo_owner.is_some()
        || settings.repo_name.is_some()
        || settings.enable_preview_environments.is_some()
        || approved
}

/// The source a settings save leaves the project with: what it names, the
/// rest as it is. A connection of zero or less removes the connection.
pub(super) fn settings_save_source(
    settings: &UpdateProjectSettingsRequest,
    current: &ProjectSource,
) -> ProjectSource {
    ProjectSource {
        git_provider_connection_id: match settings.git_provider_connection_id {
            Some(connection_id) if connection_id > 0 => Some(connection_id),
            Some(_) => None,
            None => current.git_provider_connection_id,
        },
        repo_owner: settings
            .repo_owner
            .clone()
            .unwrap_or_else(|| current.repo_owner.clone()),
        repo_name: settings
            .repo_name
            .clone()
            .unwrap_or_else(|| current.repo_name.clone()),
        branch: settings
            .main_branch
            .clone()
            .unwrap_or_else(|| current.branch.clone()),
        ..current.clone()
    }
}

/// `POST /projects/{id}/trigger-pipeline` to a protected environment
/// (ADR-136 D8). An unprotected environment is never asked about; a request
/// that comes back approved claims its approval either way.
///
/// A pipeline without a pinned commit builds the branch as it is when the
/// approved request runs; the approver is told so.
pub(super) async fn deploy_to_protected_environment(
    call: GateCall<'_>,
    project_id: i32,
    project_name: &str,
    environment: &temps_entities::environments::Model,
    payload: &super::types::TriggerPipelinePayload,
) -> Result<(), Problem> {
    if !environment.protected && call.approved.is_none() {
        return Ok(());
    }
    call.gate
        .require(
            call.auth,
            call.metadata,
            call.approved,
            SensitiveAction::DeployToProtectedEnvironment {
                project_id,
                environment_id: environment.id,
            },
            || {
                let mut details = Vec::new();
                if let Some(branch) = payload.branch.as_deref() {
                    details.push(ApprovalDetail::new("Branch", branch));
                }
                if let Some(tag) = payload.tag.as_deref() {
                    details.push(ApprovalDetail::new("Tag", tag));
                }
                details.push(ApprovalDetail::new(
                    "Commit",
                    payload.commit.clone().unwrap_or_else(|| {
                        "(latest on the branch when the approved request runs)".to_string()
                    }),
                ));
                ApprovalSubmission {
                    project_id: Some(project_id),
                    environment_id: Some(environment.id),
                    required_permission: Permission::DeploymentsCreate,
                    summary: format!(
                        "Deploying to protected environment '{}' of project '{project_name}'",
                        environment.name
                    ),
                    details,
                    // A deployment overwrites no settings.
                    precondition: None,
                    request: call.held,
                }
            },
        )
        .await
}

/// A project as [`change_project_source`] sees it.
#[derive(Debug, Clone)]
pub(super) struct CurrentProject {
    pub name: String,
    pub source: ProjectSource,
    /// [`project_state`] of the project when it was read.
    pub state: String,
}

pub(super) use crate::services::project::project_state;
#[cfg(test)]
pub(super) use crate::services::project::settings_state;

/// The one source a save is bound to, from what [`check_repository_move`] and
/// the approval gate each read. They read separately: a source that changed
/// between the two was cleared by neither check as a whole, so the save is
/// refused rather than bound to one of them.
pub(super) fn one_checked_source(
    project_id: i32,
    unmoved: Option<crate::services::CheckedSource>,
    gated: Option<crate::services::CheckedSource>,
) -> Result<Option<crate::services::CheckedSource>, Problem> {
    if let (Some(unmoved), Some(gated)) = (&unmoved, &gated) {
        let same = crate::services::CheckedSource {
            held_state: unmoved.held_state.clone(),
            ..gated.clone()
        } == *unmoved;
        if !same {
            return Err(
                crate::services::types::ProjectError::SourceChangedWhileSaving { project_id }
                    .into(),
            );
        }
    }
    // The gate's also carries the state a replayed approval was held against.
    Ok(gated.or(unmoved))
}

/// The project's name, source and settings, for [`change_project_source`].
pub(super) async fn current_source(
    projects: &crate::services::ProjectService,
    project_id: i32,
) -> Result<CurrentProject, Problem> {
    let project = projects.get_project(project_id).await?;
    Ok(CurrentProject {
        source: ProjectSource::of(&project),
        state: project_state(&project),
        name: project.name,
    })
}

#[cfg(test)]
mod tests;
