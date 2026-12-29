// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use temps_core::problemdetails::Problem;
use temps_core::UtcDateTime;
use temps_entities::project_deployment_api_access::SetDeploymentApiAccessRequest;
use temps_entities::source_type::SourceType;
use temps_environments::services::generated_value::{resolve_create_value, GenerateValueRequest};
use thiserror::Error;

#[derive(Debug, Clone, Serialize)]
pub struct EnvVarEnvironment {
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct ProjectStatistics {
    pub total_count: i64,
    pub has_completed_deployment: bool,
}

#[derive(Debug, Serialize)]
pub struct EnvVarWithEnvironments {
    pub id: i32,
    pub project_id: i32,
    pub key: String,
    pub value: String,
    /// Internal presence bit used by upgrade validation. Secret list values
    /// are masked, so callers must never infer this from the serialized value.
    #[serde(skip)]
    pub has_value: bool,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub environments: Vec<EnvVarEnvironment>,
}

#[derive(Deserialize)]
pub struct UpdateDeploymentSettingsRequest {
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
}

#[derive(Serialize)]
pub struct Project {
    pub id: i32,
    pub slug: String,
    pub name: String,
    pub repo_name: Option<String>,
    pub repo_owner: Option<String>,
    pub directory: String,
    /// When true, deploy clones only `directory` (git sparse-checkout).
    pub pull_only_root_directory: bool,
    pub main_branch: String,
    pub preset: Option<String>,
    /// Bundled template provenance persisted on the project row.
    pub template_slug: Option<String>,
    /// Logo captured in the applied service-template release. This remains
    /// stable even when the live catalog changes.
    pub service_template_image_url: Option<String>,
    /// Exact applied service-template version.
    pub service_template_version: Option<String>,
    /// Preset-specific configuration (Dockerfile path, build context, etc.)
    pub preset_config: Option<serde_json::Value>,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub automatic_deploy: bool,
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
    pub performance_metrics_enabled: bool,
    pub last_deployment: Option<UtcDateTime>,
    pub project_type: String,
    pub use_default_wildcard: bool,
    pub custom_domain: Option<String>,
    pub is_public_repo: bool,
    pub git_url: Option<String>,
    pub git_provider_connection_id: Option<i32>,
    /// Provider type behind `git_provider_connection_id` (`github`,
    /// `github_app`, `gitlab`, `gitea`, `bitbucket`, `generic`), resolved from
    /// the connection's provider row. `None` when the project has no
    /// connection (public repo, Docker image, uploaded source) or when the
    /// caller fetched the project through a path that doesn't resolve it.
    ///
    /// This is the only authoritative answer to "which Git host is this
    /// project on" — the clone URL's hostname is not, because a self-hosted
    /// instance can live on any domain and a project may have no clone URL at
    /// all.
    pub git_provider_type: Option<String>,
    /// Whether this service runs a plugin, or was created to run one and has
    /// not been deployed yet. Such a service is added, updated and removed
    /// from the plugin settings, and its address is not one people open.
    pub is_plugin: bool,
    pub is_on_demand: bool,
    pub deployment_config: Option<temps_entities::prelude::DeploymentConfig>,
    pub attack_mode: bool,
    /// The Shield mode the project's environments inherit (ADR 066 D1), as
    /// stored.
    pub shield_mode: String,
    pub ai_alert_summaries_enabled: Option<bool>,
    pub ai_api_traffic_summary_enabled: Option<bool>,
    /// Opt-in for native error-tracking source context.
    pub error_source_context_enabled: bool,
    /// Opt-in Trivy vulnerability scanning (post-deployment scan + daily rescans).
    /// Off by default — project owners explicitly enable it.
    pub vulnerability_scanning_enabled: bool,
    /// Auto-capture source root (relative to the checkout); None = build context.
    pub error_source_root: Option<String>,
    pub enable_preview_environments: bool,
    /// When true, newly-created preview environments default to on-demand mode.
    pub preview_envs_on_demand: bool,
    /// Idle timeout (seconds) for on-demand preview environments.
    pub preview_envs_idle_timeout_seconds: i32,
    /// Wake timeout (seconds) for on-demand preview environments.
    pub preview_envs_wake_timeout_seconds: i32,
    /// Source type for deployments (git, docker_image, or static_files)
    pub source_type: SourceType,
    /// Opt-in: also accept deployments from a source other than `source_type`,
    /// so a Git project can additionally be shipped from an uploaded archive
    /// (`drop`) without losing its repository. NULL/false means off.
    pub allow_alternate_sources: Option<bool>,
    /// Whether Temps runs the app (`hosted`) or only observes it (`external`).
    pub hosting: temps_entities::types::Hosting,
    /// GitLab webhook ID installed on the connected repository, if any.
    pub gitlab_webhook_id: Option<i32>,
    /// GitHub repository webhook ID Temps registered for a non-App GitHub
    /// connection (PAT/OAuth), if any.
    pub github_webhook_id: Option<i64>,
    /// ADR-027 Phase 3: whether this project's traces appear in cross-project
    /// discovery results. Default true (consistent with OSS global-observability
    /// model). Operators can set false to suppress cross-project links to this
    /// project.
    pub cross_project_trace_sharing: bool,
    /// Whether `/api/_temps*` and `/api/otel*` on this project's domains reach
    /// the project's app rather than this instance's console.
    pub serves_own_temps_api: bool,
    /// How long (hours) to retain built Docker images before nightly cleanup.
    /// None = use the system default (336 h / 14 days out of the box, from
    /// `AppSettings.image_retention.default_hours`).
    pub image_retention_hours: Option<i32>,
    /// Container log ingestion budget for this project's containers, in
    /// lines/s. None = the platform default; 0 = unlimited.
    pub log_ingest_lines_per_sec: Option<i32>,
    /// Same as `log_ingest_lines_per_sec`, in KiB of log text per second.
    pub log_ingest_kib_per_sec: Option<i32>,
}

/// What the caller is allowed to *claim*, as opposed to what it is allowed to
/// write (ADR 045).
///
/// One project property is not merely data: a slug named in a host's
/// `TEMPS_DOCKER_SOCKET_PROJECTS` decides whether that project's containers get
/// `/var/run/docker.sock`, i.e. host root. `projects.slug` is writable by any
/// project writer and derivable from the display name at create time, so
/// without this distinction a non-admin could rename a project onto a granted
/// slug and have the next deploy run as root on the granting host.
///
/// Defaults to [`Self::ProjectWriter`] — the fail-closed answer — so a caller
/// that never thought about it cannot claim a reserved slug by omission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SlugClaimAuthority {
    /// Anyone holding `ProjectsCreate`/`ProjectsWrite`. May use any slug that
    /// is not reserved by this host's grant.
    #[default]
    ProjectWriter,
    /// An instance admin (`AuthContext::is_instance_admin`). Whoever can set
    /// the environment variable on the host is the same person who is allowed
    /// to point a project at it, so this is the only role that may claim a
    /// reserved slug.
    InstanceAdmin,
}

impl SlugClaimAuthority {
    /// Derive the authority from an instance-admin check.
    pub fn from_instance_admin(is_instance_admin: bool) -> Self {
        if is_instance_admin {
            Self::InstanceAdmin
        } else {
            Self::ProjectWriter
        }
    }

    /// Whether this caller may claim a slug reserved by the host grant.
    pub fn may_claim_reserved_slug(self) -> bool {
        matches!(self, Self::InstanceAdmin)
    }
}

/// Everything the reserved-slug guard needs to know about the caller: what
/// they are allowed to claim, and how to challenge them for it (ADR 045).
///
/// A struct rather than two more parameters because the two are only ever
/// meaningful together — an authority with no way to be challenged is exactly
/// the gap the MFA step-up exists to close, and keeping them in one value
/// means a call site cannot supply one and forget the other.
pub struct SlugClaimCaller<'a> {
    pub authority: SlugClaimAuthority,
    /// Authorizer and principal for the MFA step-up challenge.
    ///
    /// `None` for callers that have no browser session at all (importers, the
    /// AI tools, tests). Those can only ever be [`SlugClaimAuthority::
    /// ProjectWriter`], which the guard refuses *before* step-up is ever
    /// consulted — and if one ever claimed `InstanceAdmin` without a way to
    /// be challenged, the guard fails closed rather than skipping the
    /// challenge.
    pub step_up: Option<SlugClaimStepUp<'a>>,
    /// The signed-in user creating the project, recorded as its creator so
    /// they may later share it while it is still open (temps-teams direct
    /// access). Separate from `step_up`: a path with no way to challenge the
    /// caller (an application's starter project) still knows who they are.
    /// `None` for importers and internal callers.
    pub creator_user_id: Option<i32>,
    /// What the approval gate answered for this creation (ADR-136). `None`
    /// for a path that does not ask it (importers, application workspaces,
    /// template runs). The project service refuses those while approvals are
    /// on, and a creation the gate let through because they were off, up to
    /// the insert itself.
    pub clearance: Option<temps_core::Clearance>,
}

/// The step-up half of [`SlugClaimCaller`].
pub struct SlugClaimStepUp<'a> {
    pub authorizer: &'a dyn temps_core::SensitiveActionAuthorizer,
    pub auth: &'a temps_auth::AuthContext,
}

impl<'a> SlugClaimCaller<'a> {
    /// The caller behind an HTTP request: their authority, and the authorizer
    /// that can challenge them.
    pub fn from_request(
        auth: &'a temps_auth::AuthContext,
        authorizer: &'a dyn temps_core::SensitiveActionAuthorizer,
    ) -> Self {
        Self {
            authority: SlugClaimAuthority::from_instance_admin(auth.is_instance_admin()),
            step_up: Some(SlugClaimStepUp { authorizer, auth }),
            creator_user_id: auth.user_id_opt(),
            clearance: None,
        }
    }

    /// A caller with no browser session and no admin authority — every
    /// non-HTTP path (importers, tests). Fail-closed by construction.
    pub fn project_writer() -> Self {
        Self {
            authority: SlugClaimAuthority::ProjectWriter,
            step_up: None,
            creator_user_id: None,
            clearance: None,
        }
    }

    /// The same caller, with what `ApprovalGate::require` answered for
    /// `SensitiveAction::CreateProject`. Only a handler that asked it has one.
    pub fn cleared(mut self, clearance: temps_core::Clearance) -> Self {
        self.clearance = Some(clearance);
        self
    }

    /// The same caller, recording `user_id` as the project's creator.
    pub fn created_by(mut self, user_id: Option<i32>) -> Self {
        self.creator_user_id = user_id;
        self
    }
}

/// Which way a reserved slug was being moved when the caller was refused
/// (ADR 045).
///
/// Both directions are admin-only, and for different reasons — so the refusal
/// has to say which one it is, or the operator reading a 403 about a slug they
/// did not type is left guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservedSlugChange {
    /// Taking a reserved slug: creating a project with it, or renaming one
    /// onto it. Grants the project host root on every host that grants the
    /// slug.
    Claim,
    /// Giving up a reserved slug the project already holds. Revokes that
    /// project's host Docker access everywhere and frees the slug for the
    /// next project created.
    Release,
}

impl ReservedSlugChange {
    /// The full sentence shown for this direction. Kept next to the grant
    /// itself so the API message, the CLI and the log line cannot drift.
    pub fn describe(self, slug: &str) -> String {
        match self {
            Self::Claim => temps_core::docker_socket_grant::reserved_slug_reason(slug),
            Self::Release => temps_core::docker_socket_grant::released_slug_reason(slug),
        }
    }
}

/// Sparse set of project settings to change.
///
/// A struct rather than a positional parameter list: the settings endpoint
/// carries 22 optional fields, several of which share a type. `name` and `slug`
/// in particular are adjacent `Option<String>`s whose meanings are not
/// interchangeable — one is a display label, the other is the routing
/// identifier — and as positional arguments they could be transposed without a
/// compile error. Every field is `None` by default; only what is set changes.
#[derive(Debug, Default, Clone)]
pub struct UpdateProjectSettingsParams {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub git_provider_connection_id: Option<i32>,
    pub main_branch: Option<String>,
    pub repo_owner: Option<String>,
    pub repo_name: Option<String>,
    pub preset: Option<String>,
    pub directory: Option<String>,
    pub attack_mode: Option<bool>,
    /// ADR 066: the Shield mode; wins over `attack_mode`, which is written
    /// to match.
    pub shield_mode: Option<temps_shield::ShieldMode>,
    pub enable_preview_environments: Option<bool>,
    pub preview_envs_on_demand: Option<bool>,
    pub preview_envs_idle_timeout_seconds: Option<i32>,
    pub preview_envs_wake_timeout_seconds: Option<i32>,
    pub preset_config: Option<serde_json::Value>,
    pub ai_alert_summaries_enabled: Option<bool>,
    pub cross_project_trace_sharing: Option<bool>,
    /// Send `/api/_temps*` and `/api/otel*` on the project's domains to its app.
    pub serves_own_temps_api: Option<bool>,
    pub error_source_context_enabled: Option<bool>,
    pub vulnerability_scanning_enabled: Option<bool>,
    pub error_source_root: Option<String>,
    pub ai_api_traffic_summary_enabled: Option<bool>,
    /// Outer `None` leaves the retention window unchanged; `Some(None)` clears
    /// the per-project override back to the system default.
    pub image_retention_hours: Option<Option<i32>>,
    /// Outer `None` leaves the override unchanged; `Some(None)` returns the
    /// project to the platform log ingestion budget; `Some(Some(0))` lifts it.
    pub log_ingest_lines_per_sec: Option<Option<i32>>,
    pub log_ingest_kib_per_sec: Option<Option<i32>>,
    /// ADR-136: what the caller's approval gate decided from. Each write of
    /// the source is refused if the locked row no longer has the source the
    /// gate read, or if nobody approved a change that by now needs it.
    pub checked_source: crate::services::project::SourceCheck,
}

/// A display-name change that actually happened.
///
/// Both ends are captured inside the transaction that performed the write and
/// under the same row lock, so the pair always describes one real transition.
/// Reading either half outside that lock would allow a concurrent rename to
/// supply one end of a transition whose other end came from a different
/// request.
#[derive(Debug, Clone)]
pub struct ProjectRename {
    /// The display name immediately before this update.
    pub from: String,
    /// The display name this update wrote.
    pub to: String,
}

/// Outcome of a project settings update.
///
/// Carries what the service actually *did* rather than leaving the caller to
/// infer it by reading the row before and after. A caller comparing its own
/// pre-read against the result would be racing any concurrent update: two
/// overlapping renames could pair one request's stale pre-read with the other's
/// persisted name and report a transition that never happened.
pub struct ProjectSettingsUpdate {
    /// The project as it stands after the update.
    pub project: Project,
    /// The rename this update performed, or `None` when no name was supplied
    /// or the supplied name matched what was already stored.
    pub rename: Option<ProjectRename>,
}

/// One environment variable supplied while creating a project.
///
/// Deserializes from either shape so clients written before `is_secret`
/// existed keep working unchanged:
///
/// * object — `{"key": "API_KEY", "value": "sk-...", "is_secret": true}`
/// * object asking the server for a value —
///   `{"key": "SESSION_SECRET", "generate": {"kind": "secret"}}`
/// * legacy tuple — `["API_KEY", "sk-..."]` (implies `is_secret: false`)
#[derive(Debug, Clone, Serialize)]
pub struct CreateProjectEnvVar {
    pub key: String,
    pub value: String,
    /// When true the value is encrypted at rest and masked in list responses.
    /// Plaintext access requires the audited reveal endpoint.
    pub is_secret: bool,
}

impl<'de> Deserialize<'de> for CreateProjectEnvVar {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Object {
                key: String,
                #[serde(default)]
                value: Option<String>,
                #[serde(default)]
                is_secret: bool,
                #[serde(default)]
                generate: Option<GenerateValueRequest>,
            },
            Tuple(String, String),
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Object {
                key,
                value,
                is_secret,
                generate,
            } => {
                // A value is required unless the server is asked to make one.
                if value.is_none() && generate.is_none() {
                    return Err(serde::de::Error::custom(format!(
                        "environment variable '{key}' needs a value or 'generate'"
                    )));
                }
                // A generated secret is made here, on the server, so it never
                // passes through the client; it is always stored as a secret.
                let (value, is_secret) = resolve_create_value(&key, value, is_secret, generate)
                    .map_err(serde::de::Error::custom)?;
                CreateProjectEnvVar {
                    key,
                    value,
                    is_secret,
                }
            }
            Repr::Tuple(key, value) => CreateProjectEnvVar {
                key,
                value,
                is_secret: false,
            },
        })
    }
}

impl CreateProjectEnvVar {
    /// Non-secret variable, the shape most callers want.
    pub fn plain(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            is_secret: false,
        }
    }
}

#[derive(Deserialize)]
pub struct CreateProjectRequest {
    pub cloudflare_enabled: Option<bool>,
    pub delivery_provider: Option<String>,
    /// What the project's deployments may do in the Temps API; `None` takes
    /// the instance's default for new projects.
    #[serde(default)]
    pub deployment_api_access: Option<SetDeploymentApiAccessRequest>,
    pub name: String,
    pub expected_slug: Option<String>,
    pub repo_name: Option<String>,
    pub repo_owner: Option<String>,
    pub directory: String,
    pub main_branch: String,
    pub preset: String,
    /// Preset-specific configuration (for Dockerfile preset, Nixpacks, etc.)
    pub preset_config: Option<serde_json::Value>,
    pub environment_variables: Option<Vec<CreateProjectEnvVar>>,
    pub automatic_deploy: bool,
    pub storage_service_ids: Vec<i32>,
    /// Variable aliases to set on each storage link, by service id: app name
    /// → injected name (`{"DATABASE_URL": "POSTGRES_URL"}`). Set before the
    /// first deployment is queued.
    #[serde(default)]
    pub storage_service_env_aliases: BTreeMap<i32, BTreeMap<String, String>>,
    /// Services whose authorization relied on their one-time creator claim.
    /// Internal only: handlers populate this after access checks.
    #[serde(default)]
    pub storage_service_claim_ids: Vec<i32>,
    #[serde(default)]
    pub storage_service_claim_user_id: Option<i32>,
    pub is_public_repo: Option<bool>,
    pub git_url: Option<String>,
    pub git_provider_connection_id: Option<i32>,
    pub exposed_port: Option<i32>,
    /// Optional curated-template resource profile. Generic callers leave
    /// these unset and receive the platform defaults.
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
    /// Source type for deployments (git, docker_image, or static_files)
    #[serde(default)]
    pub source_type: SourceType,
    /// Bounded template provenance: a reviewed bundled slug or the fixed
    /// `custom` marker. Internal only; operator-defined slugs are never
    /// persisted here.
    #[serde(default)]
    pub template_slug: Option<String>,
    /// `external` creates a project Temps never deploys: the app runs
    /// elsewhere and only sends its telemetry.
    #[serde(default)]
    pub hosting: temps_entities::types::Hosting,
}

/// A managed service to create together with a new project and link to it.
pub struct NewManagedService {
    /// What to create. Project creation only creates standalone services on
    /// this server; a cluster starts in the background and cannot be undone
    /// with the project, so it is created on its own and linked by id.
    pub request: temps_providers::CreateExternalServiceRequest,
    /// Variable aliases for the service's link: app name → injected name.
    pub env_aliases: BTreeMap<String, String>,
}

/// The managed services a project creation creates, and on whose behalf.
#[derive(Default)]
pub struct NewManagedServices {
    pub services: Vec<NewManagedService>,
    /// Recorded as each service's creator; `None` for paths with no user.
    pub created_by_user_id: Option<i32>,
}

/// `app.example.com (binding 3), www.example.com (binding 4)` -- names both
/// the hostname a user recognises and the binding id an administrator acts on.
pub(crate) fn describe_delivery_bindings(hostnames: &[String], binding_ids: &[i32]) -> String {
    hostnames
        .iter()
        .zip(binding_ids)
        .map(|(hostname, binding_id)| format!("{hostname} (binding {binding_id})"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Error, Debug)]
pub enum ProjectError {
    /// A plugin refuses where this project's deployments come from.
    #[error(transparent)]
    SourceRefused(#[from] temps_core::WorkloadSourceError),
    #[error("Active environment {environment_id} in project {project_id} was not found")]
    PipelineEnvironmentNotFound {
        project_id: i32,
        environment_id: i32,
    },
    #[error(
        "Failed to load pipeline environment {environment_id} in project {project_id}: {source}"
    )]
    PipelineEnvironmentLookup {
        project_id: i32,
        environment_id: i32,
        source: sea_orm::DbErr,
    },

    #[error("Database connection error: {0}")]
    DatabaseConnectionError(String),

    #[error("Project not found")]
    NotFound(String),

    #[error("Git provider connection {connection_id} not found or not accessible")]
    GitProviderConnectionNotFound { connection_id: i32 },

    /// The caller may not attach this git connection to a project.
    #[error(transparent)]
    GitConnectionAccess(#[from] temps_git::ConnectionAccessError),
    #[error("The connection or repository of project {project_id} changed while this request was being saved, so git connection {connection_id} was not checked for it. Reload the project and try again")]
    GitSourceChangedMeanwhile { project_id: i32, connection_id: i32 },
    /// Another change of the project's git settings or webhooks is still
    /// talking to the git provider. Nothing was changed.
    #[error("Another change to the git settings or webhook of project {project_id} was still running after {waited_seconds} seconds, so this one was not made. Try again in a moment")]
    GitChangeInProgress {
        project_id: i32,
        waited_seconds: u64,
    },

    #[error("Database error: {reason}")]
    DatabaseError { reason: String },

    #[error("Slug already exists: {0}")]
    SlugAlreadyExists(String),

    #[error("A project with slug '{slug}' was created concurrently. Please retry.")]
    SlugConflict { slug: String },

    /// ADR-136: the source changed between the request's approval check and
    /// its write.
    #[error(
        "The source of project {project_id} changed after this request was checked, so the request \
         was refused without changing the source. Reload the project and try again"
    )]
    SourceChangedWhileSaving { project_id: i32 },

    /// ADR-136: approvals or the protection of an environment were turned on
    /// between the request's approval check and its write.
    #[error(
        "Changing the source or the build settings of project {project_id} needs a second person's \
         approval since this request was checked, so they were not changed. Send the request again \
         to have it held for approval"
    )]
    SourceNeedsSecondPerson { project_id: i32 },
    /// What let the request past its approval gate no longer holds (ADR-136).
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),

    /// Another active project already uses this display name. Names are what
    /// the console, CLI and notifications show, so two projects called the
    /// same thing are indistinguishable everywhere except their URL slug.
    #[error(
        "A project named '{name}' already exists. Choose a different name, or rename or delete the existing project first."
    )]
    NameAlreadyExists { name: String },

    #[error("Failed to create default environment for project {project_id}: {reason}")]
    EnvironmentCreationFailed { project_id: i32, reason: String },

    #[error("Failed to create environment variable '{key}' for project {project_id}: {reason}")]
    EnvVarCreationFailed {
        project_id: i32,
        key: String,
        reason: String,
    },

    #[error("Failed to link storage services {service_ids:?} to project {project_id}: {reason}")]
    StorageLinksFailed {
        project_id: i32,
        service_ids: Vec<i32>,
        reason: String,
    },

    /// A managed service requested with a new project cannot be created as
    /// asked. Checked before anything is created.
    #[error("Managed service '{service_name}' for project '{project_name}' is invalid: {reason}")]
    ManagedServiceInvalid {
        project_name: String,
        service_name: String,
        reason: String,
    },

    /// Another managed service already has the name a new project asked for.
    #[error(
        "Managed service '{service_name}' for project '{project_name}' cannot be created: service {existing_service_id} already has that name"
    )]
    ManagedServiceNameTaken {
        project_name: String,
        service_name: String,
        existing_service_id: i32,
    },

    /// Another service has the container a new project's managed service would
    /// take, under a name of its own. The project and every service created
    /// for it were removed.
    #[error("Managed service for project '{project_name}' cannot be created: {reason}")]
    ManagedServiceContainerNameTaken {
        project_name: String,
        /// Names both services, and says to choose another name.
        reason: String,
    },

    /// Creating a managed service for a new project failed. The project and
    /// every service created for it were removed.
    #[error(
        "Failed to create managed service '{service_name}' for project {project_id}: {reason}"
    )]
    ManagedServiceCreationFailed {
        project_id: i32,
        service_name: String,
        reason: String,
    },

    /// Project creation failed and undoing what it had created failed too:
    /// `leftovers` names what is still there, for the operator to remove.
    #[error(
        "Creating project {project_id} failed ({cause}), and cleaning up after it also failed: {leftovers}"
    )]
    CreationRollbackIncomplete {
        project_id: i32,
        cause: Box<ProjectError>,
        leftovers: String,
    },

    /// A project update does not change its storage links, so it cannot
    /// change their variable aliases either. Refused instead of answering
    /// success and dropping them; a link's aliases are set on the link.
    #[error(
        "Updating project {project_id} does not change its storage links, so it cannot set variable aliases for storage services {service_ids:?}. Set them on the link instead: `temps services link --id <service> --project <project> --env-alias APP_NAME=INJECTED_NAME`."
    )]
    StorageAliasesOnUpdate {
        project_id: i32,
        service_ids: Vec<i32>,
    },

    #[error(
        "Project '{name}' was not created: second-person approvals are on, and a project created \
         this way cannot be held for approval. Create it with POST /projects or \
         POST /projects/from-template, which wait for the approval"
    )]
    CreationNeedsSecondPerson { name: String },

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error("GitHub error: {0}")]
    GitHubError(String),

    #[error("{provider} API rate limit reached while deploying project {project_id}")]
    PublicRepoRateLimited {
        project_id: i32,
        project_slug: String,
        provider: String,
    },

    #[error("Deployment error: {0}")]
    DeploymentError(String),

    #[error("Failed to remove deployment containers for project {project_id}: {reason}")]
    DeploymentCleanupFailed { project_id: i32, reason: String },

    /// The proxy route-reload signal could not be published, so the write that
    /// changed the public ports was rolled back.
    ///
    /// `rolled_back_scope` describes *what* was rolled back, because it differs
    /// by caller and an operator debugging this alone cannot see which path they
    /// hit. `update_git_settings` performs all of its writes in the one
    /// transaction, so nothing survives. `update_project_settings` is a chain of
    /// independent commits and only its final transaction rolls back — earlier
    /// steps in the same request may already be persisted. Claiming "nothing was
    /// saved" there would be false.
    #[error(
        "Project {project_id}'s proxy routes could not be signalled for reload. \
         {rolled_back_scope} Retry once the database is reachable."
    )]
    RouteReloadFailed {
        project_id: i32,
        rolled_back_scope: String,
    },

    #[error(
        "Project {project_id} still delivers {} through a CDN ({binding_count} delivery binding(s)); remove CDN/DNS delivery for these domains before deleting the project, so Temps can clean up their DNS records and CDN hostnames. Delivery is removed from the project's Domains settings and requires DNS management permissions (DNS providers and DNS automation write); ask an administrator with those permissions if you do not have them",
        describe_delivery_bindings(hostnames, binding_ids)
    )]
    DeliveryBindingsExist {
        project_id: i32,
        binding_count: usize,
        /// Hostnames still delivered, in the same order as `binding_ids`.
        hostnames: Vec<String>,
        binding_ids: Vec<i32>,
    },

    /// Post-migration maintenance has not yet dropped the foreign keys from
    /// the telemetry tables into the project delete cascade. Deleting now
    /// would cascade through every chunk of those tables in one transaction,
    /// which is slow and can run PostgreSQL out of lock slots, so the delete
    /// is refused before anything is torn down.
    #[error(
        "Project {project_id} cannot be deleted yet: post-migration maintenance has not finished \
         detaching the telemetry tables from projects ({} foreign key(s) left: {}). Deleting now \
         would cascade through every chunk of those tables in one transaction, which can run \
         PostgreSQL out of lock slots. Maintenance runs in the background after the server \
         starts; run `temps migrate` to finish it now, or `temps doctor` to see why it has not \
         finished, then retry the delete",
        foreign_keys.len(),
        foreign_keys.join(", ")
    )]
    TelemetryDetachPending {
        project_id: i32,
        /// `table.constraint` of each foreign key still in place.
        foreign_keys: Vec<String>,
    },

    /// The final delete of a fenced project kept meeting a deadlock or a
    /// serialization failure with concurrent work on the same project. Every
    /// attempt of that final transaction rolled back, so the project's rows
    /// are all still there; its workloads and archives were already torn
    /// down before it. The project stays marked deleted, which every read
    /// answers as gone, and a later delete finishes it.
    #[error(
        "Project {project_id} could not be deleted: concurrent work on it conflicted with the \
         final delete {attempts} time(s) in a row ({source}). Its rows were not removed, but its \
         containers and archives may already be; it stays marked deleted and is answered as not \
         found, and deleting it again will finish the delete"
    )]
    DeleteContended {
        project_id: i32,
        attempts: u32,
        source: sea_orm::DbErr,
    },

    #[error("Other error: {0}")]
    Other(String),

    #[error("Pipeline error: {0}")]
    PipelineError(String),

    #[error("Invalid git URL '{url}': {reason}")]
    InvalidGitUrl { url: String, reason: String },

    /// The configured root directory is not in the repository at the
    /// configured branch (issue #1350). Only raised on proof of absence: the
    /// provider listed the parent directory and it has no such entry.
    #[error(
        "Root directory '{directory}' does not exist in {repository} on branch '{branch}': \
         {explanation}. Choose a directory that exists on that branch, or push it first."
    )]
    DirectoryNotInRepository {
        repository: String,
        branch: String,
        directory: String,
        explanation: String,
    },

    /// The caller tried to move a slug this host grants `/var/run/docker.sock`
    /// to (ADR 045) without being an instance admin — either taking it
    /// (create, or rename onto it) or giving it up (rename away from it).
    ///
    /// Carries the slug because the operator who set the variable is often the
    /// person hitting this, and "which slug?" is their first question, and the
    /// direction because the two refusals have different remedies.
    #[error("{}", change.describe(slug))]
    DockerSocketSlugReserved {
        slug: String,
        change: ReservedSlugChange,
    },

    /// The caller tried to deploy a project that holds host Docker access
    /// (ADR 045) without being an instance admin.
    ///
    /// Distinct from the slug variants: nothing about the *project* is being
    /// changed here, so "reserved slug" would be the wrong thing to tell the
    /// caller. What is refused is running code as host root.
    #[error(
        "{}",
        temps_core::docker_socket_grant::granted_project_deploy_reason(slug)
    )]
    DockerSocketDeployRequiresAdmin { slug: String },

    /// The caller tried to change a setting that decides what a project
    /// holding host Docker access (ADR 045) *runs* — its runtime image and
    /// command, or its source repository — without being an instance admin.
    ///
    /// Distinct from [`Self::DockerSocketDeployRequiresAdmin`]: no deployment
    /// was requested. The write plants the input that a later deployment —
    /// quite possibly an admin's, or an automatic one from a git push —
    /// executes as host root, which is why gating only the deploy request
    /// leaves the same outcome reachable in two steps.
    ///
    /// `field` is the caller-facing name of the setting, because a settings
    /// patch carries many fields and the refusal has to say which one.
    #[error(
        "{}",
        temps_core::docker_socket_grant::granted_project_write_reason(slug, field)
    )]
    DockerSocketWriteRequiresAdmin { slug: String, field: String },

    /// An admin cleared the reserved-slug authority check but has not
    /// verified recently enough (ADR 045 + the shared sensitive-action
    /// policy).
    ///
    /// Carries the `Problem` that `require_sensitive_action` already built —
    /// a 428 with `error_code: STEP_UP_REQUIRED`, the action name and the
    /// MFA-setup hint. Re-deriving that here would be a second copy of a
    /// contract the console already parses, so it is passed through verbatim
    /// by `From<ProjectError> for Problem`.
    #[error(
        "Additional verification is required before moving a slug that grants host Docker access"
    )]
    SlugClaimStepUpRequired { problem: Box<Problem> },

    /// A one-service project was asked to move onto a template release that
    /// has several services. Only the first service's runtime could be
    /// applied, so the release must be deployed as a whole app instead.
    #[error(
        "Project {project_id} runs a single service of template '{template_slug}', but release {template_slug}@{target_version} has {service_count} services that must be created together; it cannot be upgraded one service at a time. Deploy the template as a whole app instead"
    )]
    SingleServiceUpgradeToMultiService {
        project_id: i32,
        template_slug: String,
        target_version: String,
        service_count: usize,
    },
}

/// Detect a Postgres unique-violation regardless of the variant Sea-ORM
/// happens to wrap the underlying error in (Exec, Query, RecordNotInserted,
/// connection-level errors during insert). We check for SQLSTATE `23505` and
/// the textual marker `UNIQUE` / `duplicate key` so this works across
/// sqlx, runtime-tokio-rustls, and the legacy backends.
pub(crate) fn is_unique_violation(error: &sea_orm::DbErr) -> bool {
    if matches!(error, sea_orm::DbErr::RecordNotInserted) {
        return true;
    }
    let msg = error.to_string();
    msg.contains("23505")
        || msg.contains("duplicate key")
        || msg.contains("UNIQUE constraint")
        || msg.contains("UNIQUE violation")
}

impl From<sea_orm::DbErr> for ProjectError {
    fn from(error: sea_orm::DbErr) -> Self {
        match error {
            sea_orm::DbErr::RecordNotFound(_) => ProjectError::NotFound(error.to_string()),
            ref e if is_unique_violation(e) => ProjectError::DatabaseError {
                reason: format!("Unique constraint violated: {}", error),
            },
            sea_orm::DbErr::Exec(ref err) if err.to_string().contains("FOREIGN KEY") => {
                ProjectError::DatabaseError {
                    reason: "A foreign key constraint was violated".to_string(),
                }
            }
            _ => ProjectError::DatabaseError {
                reason: error.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_project_env_var_accepts_object_form_with_secret_flag() {
        let parsed: CreateProjectEnvVar =
            serde_json::from_str(r#"{"key":"API_KEY","value":"sk-live","is_secret":true}"#)
                .expect("object form should deserialize");

        assert_eq!(parsed.key, "API_KEY");
        assert_eq!(parsed.value, "sk-live");
        assert!(parsed.is_secret);
    }

    #[test]
    fn create_project_env_var_object_form_defaults_is_secret_to_false() {
        let parsed: CreateProjectEnvVar = serde_json::from_str(r#"{"key":"PORT","value":"8080"}"#)
            .expect("is_secret should be optional");

        assert_eq!(parsed.key, "PORT");
        assert!(!parsed.is_secret);
    }

    #[test]
    fn create_project_env_var_accepts_legacy_tuple_form() {
        // Clients written before `is_secret` existed send `["KEY", "value"]`.
        let parsed: Vec<CreateProjectEnvVar> =
            serde_json::from_str(r#"[["PORT","8080"],["DEBUG","1"]]"#)
                .expect("legacy tuple form must keep working");

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].key, "PORT");
        assert_eq!(parsed[0].value, "8080");
        assert!(!parsed[0].is_secret);
        assert_eq!(parsed[1].key, "DEBUG");
        assert!(!parsed[1].is_secret);
    }

    #[test]
    fn create_project_env_var_mixes_both_forms_in_one_list() {
        let parsed: Vec<CreateProjectEnvVar> = serde_json::from_str(
            r#"[["PORT","8080"],{"key":"API_KEY","value":"sk","is_secret":true}]"#,
        )
        .expect("both forms should coexist");

        assert!(!parsed[0].is_secret);
        assert!(parsed[1].is_secret);
    }

    #[test]
    fn create_project_env_var_generates_a_secret_on_request() {
        let parsed: Vec<CreateProjectEnvVar> = serde_json::from_str(
            r#"[{"key":"SESSION_SECRET","generate":{"kind":"secret"}},
                {"key":"SHORT","generate":{"kind":"secret","bytes":16}}]"#,
        )
        .expect("generate is accepted without a value");
        assert_eq!(parsed[0].key, "SESSION_SECRET");
        assert_eq!(parsed[0].value.len(), 64);
        assert!(parsed[0].value.bytes().all(|c| c.is_ascii_hexdigit()));
        assert!(parsed[0].is_secret, "a generated value is always secret");
        assert_eq!(parsed[1].value.len(), 32);
    }

    #[test]
    fn create_project_env_var_refuses_a_value_with_generate_or_a_bad_size() {
        let both = serde_json::from_str::<CreateProjectEnvVar>(
            r#"{"key":"K","value":"typed","generate":{"kind":"secret"}}"#,
        )
        .unwrap_err();
        assert!(both.to_string().contains("not both"), "{both}");
        let size = serde_json::from_str::<CreateProjectEnvVar>(
            r#"{"key":"K","generate":{"kind":"secret","bytes":8}}"#,
        )
        .unwrap_err();
        assert!(size.to_string().contains("not 8"), "{size}");
    }

    #[test]
    fn create_project_env_var_rejects_malformed_entries() {
        assert!(serde_json::from_str::<CreateProjectEnvVar>(r#"["ONLY_KEY"]"#).is_err());
        assert!(serde_json::from_str::<CreateProjectEnvVar>(r#"{"key":"K"}"#).is_err());
    }

    #[test]
    fn create_project_request_parses_env_vars_with_secrets() {
        let request: CreateProjectRequest = serde_json::from_str(
            r#"{
                "name": "api",
                "directory": ".",
                "main_branch": "main",
                "preset": "dockerfile",
                "environment_variables": [
                    {"key": "DATABASE_URL", "value": "postgres://x", "is_secret": true},
                    ["LOG_LEVEL", "info"]
                ],
                "automatic_deploy": true,
                "storage_service_ids": []
            }"#,
        )
        .expect("request should deserialize");

        assert_eq!(request.cloudflare_enabled, None);
        let env_vars = request.environment_variables.expect("env vars present");
        assert_eq!(env_vars.len(), 2);
        assert!(env_vars[0].is_secret);
        assert!(!env_vars[1].is_secret);
    }
}
