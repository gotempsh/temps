// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the project handlers tell a second person about a change that waits
//! for their approval (ADR-136).
//!
//! Each function is the handler's gate for one action: it asks the policy,
//! and when the policy wants a second person it records the request with a
//! description built here. Descriptions name things (a repository, a branch,
//! which checks are turned off, how many variables); they never carry a
//! variable's value or a credential. A value that decides what runs and may
//! hold a secret, such as a build command, is a sealed detail: it is stored
//! encrypted and shown to a person who can decide the request, who also sees
//! every field the request sets.

use temps_auth::{ApprovalGate, ApprovalSubmission, AuthContext, Permission};
use temps_core::problemdetails::Problem;
use temps_core::{
    ApprovalDetail, ApprovedChange, Clearance, ReplayableRequest, RequestMetadata, SensitiveAction,
};
use temps_entities::compose_security::ComposeSecurityPolicy;
use temps_entities::source_type::SourceType;

use super::types::{CreateProjectRequest, UpdateProjectSettingsRequest};
use crate::services::SourceCheck;

/// Who is asking, and on which request: what every gate needs.
pub(super) struct GateCall<'a> {
    pub gate: &'a ApprovalGate,
    pub auth: &'a AuthContext,
    pub metadata: &'a RequestMetadata,
    pub approved: Option<&'a ApprovedChange>,
    pub held: ReplayableRequest,
}

/// Told to the approver when what they approve runs with the host's Docker
/// socket (ADR-045).
fn socket_warning(holds_docker_socket: bool) -> Option<ApprovalDetail> {
    holds_docker_socket.then(|| {
        ApprovalDetail::new(
            "Host Docker access",
            "This project's containers get the host's Docker socket: what they run is root on \
             the server",
        )
    })
}

/// Whether the creation this request asks for gets the host's Docker
/// socket, once the person asking is allowed to claim such a slug.
///
/// `false` when the gate lets the request through or it is the approved one
/// being run: then the service checks its caller as it always did.
pub(super) async fn preflight_creation(
    call: &GateCall<'_>,
    projects: &crate::services::ProjectService,
    authorizer: &dyn temps_core::SensitiveActionAuthorizer,
    name: &str,
    expected_slug: Option<&str>,
) -> Result<bool, Problem> {
    if call.approved.is_some()
        || call
            .gate
            .allows(call.auth, &SensitiveAction::CreateProject)
            .await
            .is_some()
    {
        return Ok(false);
    }
    let caller = crate::services::types::SlugClaimCaller::from_request(call.auth, authorizer);
    Ok(projects
        .preflight_new_project(name, expected_slug, &caller)
        .await?)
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

/// The repository a deployment clones, as the download step picks it: the
/// URL of a public repository, else the one named by owner and name, read
/// through the Git connection. A project can hold both, and the console saves
/// a URL for connected repositories too, so showing the wrong one would hide
/// a move to another repository.
fn cloned_repository(
    is_public_repo: bool,
    git_url: Option<&str>,
    owner: Option<&str>,
    name: Option<&str>,
) -> String {
    let named = name.is_some_and(|name| !name.is_empty());
    match git_url.filter(|url| !url.is_empty()) {
        Some(url) if is_public_repo || !named => shown_git_url(url),
        Some(_) | None => repository(owner, name),
    }
}

/// `PUT /projects/{id}/compose-security`.
pub(super) async fn compose_security_policy(
    call: GateCall<'_>,
    project_id: i32,
    policy: &ComposeSecurityPolicy,
) -> Result<Clearance, Problem> {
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
    holds_docker_socket: bool,
) -> Result<Clearance, Problem> {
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
                        cloned_repository(
                            project.is_public_repo.unwrap_or(false),
                            project.git_url.as_deref(),
                            project.repo_owner.as_deref(),
                            project.repo_name.as_deref(),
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
                details.push(ApprovalDetail::new(
                    "Its apps' access to the Temps API",
                    super::api_access::described(project.deployment_api_access.as_ref()),
                ));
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
                details.extend(socket_warning(holds_docker_socket));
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
    holds_docker_socket: bool,
) -> Result<Clearance, Problem> {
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
                details.push(ApprovalDetail::new(
                    "Its apps' access to the Temps API",
                    super::api_access::described(request.deployment_api_access.as_ref()),
                ));
                if let Some(image) = request.image.as_deref() {
                    details.push(ApprovalDetail::new("Image", image));
                }
                if let Some(repository_name) = request.repository_name.as_deref() {
                    details.push(ApprovalDetail::new(
                        "New repository",
                        repository(request.repository_owner.as_deref(), Some(repository_name)),
                    ));
                }
                if let Some(connection_id) = request.git_provider_connection_id {
                    details.push(ApprovalDetail::new(
                        "Git connection",
                        connection(Some(connection_id)),
                    ));
                }
                if !request.environment_variables.is_empty() {
                    details.push(ApprovalDetail::new(
                        "Environment variables",
                        format!("{} (values not shown)", request.environment_variables.len()),
                    ));
                }
                details.extend(socket_warning(holds_docker_socket));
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
///
/// A project may hold both a URL and an owner and name; `is_public_repo`
/// says which of them is cloned, so it is as much a part of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProjectSource {
    pub source_type: SourceType,
    pub git_provider_connection_id: Option<i32>,
    pub git_url: Option<String>,
    pub is_public_repo: bool,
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
            is_public_repo: project.is_public_repo,
            repo_owner: project.repo_owner.clone().unwrap_or_default(),
            repo_name: project.repo_name.clone().unwrap_or_default(),
            branch: project.main_branch.clone(),
        }
    }

    fn repository(&self) -> String {
        cloned_repository(
            self.is_public_repo,
            self.git_url.as_deref(),
            Some(self.repo_owner.as_str()),
            Some(self.repo_name.as_str()),
        )
    }

    fn url(&self) -> String {
        self.git_url
            .as_deref()
            .map_or_else(|| "(none)".to_string(), shown_git_url)
    }

    fn cloned_from(&self) -> &'static str {
        if self.is_public_repo {
            "its public URL"
        } else {
            "the Git connection"
        }
    }
}

impl From<&ProjectSource> for crate::services::CheckedSource {
    fn from(source: &ProjectSource) -> Self {
        Self {
            source_type: source.source_type,
            git_provider_connection_id: source.git_provider_connection_id,
            git_url: source.git_url.clone(),
            is_public_repo: source.is_public_repo,
            repo_owner: source.repo_owner.clone(),
            repo_name: source.repo_name.clone(),
            main_branch: source.branch.clone(),
            build_state: None,
            held_state: None,
            approved: None,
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
/// Returns what the decision was made from: the handler hands it to the
/// write, which refuses if the project's source is no longer that once it
/// holds the row lock. Otherwise a request let through as "no change" could
/// write back a source an approved change replaced after this read. A request
/// nobody approved is also asked about again there, since approvals or an
/// environment's protection may be turned on before it writes.
pub(super) async fn change_project_source<L, Fut, W>(
    call: GateCall<'_>,
    project_id: i32,
    load_current: L,
    wanted: W,
) -> Result<SourceCheck, Problem>
where
    L: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<CurrentProject, Problem>>,
    W: FnOnce(&ProjectSource) -> ProjectSource,
{
    let action = SensitiveAction::ChangeProjectSource { project_id };
    if call.approved.is_none() && call.gate.allows(call.auth, &action).await.is_some() {
        return Ok(SourceCheck::ApprovalsOff);
    }
    let CurrentProject {
        name: project_name,
        slug: _,
        source: current,
        state,
        build,
        holds_docker_socket,
    } = load_current().await?;
    // A replayed approval also binds the write to the whole project it was
    // held against: the gate checks that state here, the write again under
    // its row lock.
    let checked = crate::services::CheckedSource {
        held_state: call.approved.is_some().then(|| state.clone()),
        build_state: build.as_ref().map(|build| build.state.clone()),
        ..crate::services::CheckedSource::from(&current)
    };
    let wanted = wanted(&current);
    // Only read for a project with a protected environment, which Temps can
    // rebuild from the project's settings without anybody deploying.
    let changed_build = build.map(|build| build.changed).unwrap_or_default();
    if call.approved.is_none() && wanted == current && changed_build.is_empty() {
        return Ok(SourceCheck::Against(checked));
    }
    let clearance = call
        .gate
        .require(call.auth, call.metadata, call.approved, action, || {
            let mut details = vec![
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
            ];
            // Which of the two repositories a project may hold is cloned, and
            // the one that is not: changing either decides what runs, now or
            // once the other is switched.
            if wanted.is_public_repo != current.is_public_repo {
                details.push(ApprovalDetail::new(
                    "Cloned from",
                    format!("{} (now {})", wanted.cloned_from(), current.cloned_from()),
                ));
            }
            if wanted.git_url != current.git_url {
                details.push(ApprovalDetail::new(
                    "Repository URL",
                    format!("{} (now {})", wanted.url(), current.url()),
                ));
            }
            details.extend(changed_build.iter().map(|setting| {
                let value = format!(
                    "{} (now {})",
                    optional(Some(setting.wanted.as_str())),
                    optional(Some(setting.current.as_str()))
                );
                if setting.sealed {
                    ApprovalDetail::sealed(setting.name.as_str(), value)
                } else {
                    ApprovalDetail::new(setting.name.as_str(), value)
                }
            }));
            details.extend(socket_warning(holds_docker_socket));
            ApprovalSubmission {
                project_id: Some(project_id),
                environment_id: None,
                required_permission: Permission::ProjectsWrite,
                summary: format!("Changing the source of project '{project_name}'"),
                details,
                // These requests write every setting they carry, so an
                // approval only stands for the project as it was when the
                // request was held.
                precondition: Some(state),
                request: call.held,
            }
        })
        .await?;
    Ok(match clearance {
        approved @ Clearance::Approved { .. } => {
            SourceCheck::Against(crate::services::CheckedSource {
                approved: Some(Box::new(approved)),
                ..checked
            })
        }
        // Approvals were turned off since the first question: nobody was
        // asked, so the write asks again.
        Clearance::NotAsked { .. } | Clearance::Settled => SourceCheck::ApprovalsOff,
    })
}

/// Whether `POST /projects/{id}/settings` asks [`change_project_source`],
/// which reads the project's source when the policy wants a second person
/// and hands it to the write; the write refuses under its row lock if the
/// source changed in between (ADR-136 D5). That is a save naming a
/// repository, a connection or a branch, which may be a change of source; a
/// save setting the preview environments toggle, which decides what a branch
/// push runs and so must apply to the source it was read with; one naming
/// the root directory, the preset or its settings, which decide what the
/// code builds into; and a replayed approval. With approvals off the gate answers before the project is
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
        || settings.directory.is_some()
        || settings.preset.is_some()
        || settings.preset_config.is_some()
        || approved
}

/// The source `POST /projects/{id}/git` leaves the project with.
pub(super) fn git_settings_source(
    settings: &super::types::UpdateGitSettingsRequest,
    current: &ProjectSource,
) -> ProjectSource {
    ProjectSource {
        // Saving Git settings makes the project a Git project.
        source_type: SourceType::Git,
        git_provider_connection_id: match settings.git_provider_connection_id {
            Some(connection_id) if connection_id > 0 => Some(connection_id),
            Some(_) => None,
            None => current.git_provider_connection_id,
        },
        git_url: settings
            .git_url
            .clone()
            .filter(|url| !url.is_empty())
            .or_else(|| current.git_url.clone()),
        is_public_repo: settings.is_public_repo.unwrap_or(current.is_public_repo),
        repo_owner: settings.repo_owner.clone(),
        repo_name: settings.repo_name.clone(),
        branch: settings.main_branch.clone(),
    }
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
/// The deployment is made later, from a queue. It carries the answer, and is
/// refused there when the environment is protected by then, or the project
/// is no longer the one that was approved.
///
/// A pipeline without a pinned commit builds the branch as it is when the
/// approved request runs; the approver is told so.
pub(super) async fn deploy_to_protected_environment(
    call: GateCall<'_>,
    project: &crate::services::types::Project,
    holds_docker_socket: bool,
    environment: &temps_entities::environments::Model,
    payload: &super::types::TriggerPipelinePayload,
) -> Result<Clearance, Problem> {
    if !environment.protected && call.approved.is_none() {
        return Ok(Clearance::NotAsked {
            action: "deploy_to_protected_environment",
        });
    }
    let (project_id, project_name) = (project.id, project.name.as_str());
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
                let source = ProjectSource::of(project);
                details.push(ApprovalDetail::new("Repository", source.repository()));
                details.push(ApprovalDetail::new(
                    "Root directory",
                    optional(Some(project.directory.as_str())),
                ));
                details.push(ApprovalDetail::new(
                    "Build preset",
                    optional(project.preset.as_deref()),
                ));
                // The commands the build runs and the Compose file it
                // starts are the project's, not the request's.
                if let Some(config) = project
                    .preset_config
                    .as_ref()
                    .and_then(serde_json::Value::as_object)
                {
                    details.extend(config.iter().filter(|(_, value)| !value.is_null()).map(
                        |(name, value)| {
                            ApprovalDetail::sealed(
                                name.as_str(),
                                crate::services::shown_setting(Some(value)),
                            )
                        },
                    ));
                }
                details.extend(socket_warning(holds_docker_socket));
                ApprovalSubmission {
                    project_id: Some(project_id),
                    environment_id: Some(environment.id),
                    required_permission: Permission::DeploymentsCreate,
                    summary: format!(
                        "Deploying to protected environment '{}' of project '{project_name}'",
                        environment.name
                    ),
                    details,
                    // The request names a ref; the project's settings say what
                    // it is fetched from and how it is built.
                    precondition: Some(deploy_state(project, environment)),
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
    pub slug: String,
    pub source: ProjectSource,
    /// [`project_state`] of the project when it was read.
    pub state: String,
    /// What the request does to the build, for a project with a protected
    /// environment.
    pub build: Option<crate::services::BuildChange>,
    /// Whether its containers get the host's Docker socket (ADR-045).
    pub holds_docker_socket: bool,
}

#[cfg(test)]
pub(super) use crate::services::project::settings_state;
pub(super) use crate::services::project::{deploy_state, project_state};

/// The project's name, source and settings, for [`change_project_source`].
///
/// `requester` is who asks, unless this is the approved request being run:
/// a project that holds the host's Docker socket takes a change of what it
/// runs from an administrator only (ADR-045), and the write that checks it
/// runs with the approver's authority. `build` is what the request says
/// about the build.
pub(super) async fn current_source(
    projects: &crate::services::ProjectService,
    project_id: i32,
    requester: Option<&AuthContext>,
    build: crate::services::BuildPatch,
) -> Result<CurrentProject, Problem> {
    let project = projects.get_project(project_id).await?;
    if let Some(requester) = requester {
        projects.guard_granted_project_write(
            &project.slug,
            "the source repository, branch, directory or build preset",
            temps_core::docker_socket_grant::DeployCaller::from_instance_admin(
                requester.is_instance_admin(),
            ),
        )?;
    }
    Ok(CurrentProject {
        source: ProjectSource::of(&project),
        state: project_state(&project),
        build: projects.protected_build_change(project_id, build).await?,
        holds_docker_socket: projects.holds_docker_socket(&project.slug),
        slug: project.slug,
        name: project.name,
    })
}

/// Who a creation belongs to: the person who asked for it. An approved one
/// runs as the approver, who neither manages access to the project nor owns
/// the requester's Git connection.
pub(super) fn creation_owner(auth: &AuthContext, approved: Option<&ApprovedChange>) -> Option<i32> {
    approved
        .and_then(ApprovedChange::requested_by)
        .or_else(|| auth.user_id_opt())
}

#[cfg(test)]
mod tests;
