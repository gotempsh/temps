// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use temps_core::docker_socket_grant::DockerSocketCapability;
use temps_core::UtcDateTime;
use temps_entities::deployment_config::DeploymentConfig;
use temps_entities::project_deployment_api_access::{
    DeploymentApiAccess, SetDeploymentApiAccessRequest,
};
use temps_entities::source_type::SourceType;
use temps_presets::templates::{EnvVarTemplate, ServiceTemplateInstance, TemplateService};
use utoipa::ToSchema;

use crate::services::custom_domains::CustomDomainService;
use crate::services::project::ProjectService;
use crate::services::types::{CreateProjectEnvVar, ProjectError};
use http::StatusCode;
use std::sync::Arc;
use temps_core::problemdetails;
use temps_core::problemdetails::Problem;
use temps_core::AuditLogger;
use temps_presets::preset_config_schema::PresetConfigSchema;

pub struct AppState {
    pub project_service: Arc<ProjectService>,
    pub external_service_manager: Arc<temps_providers::ExternalServiceManager>,
    pub deployment_canceller: Arc<dyn temps_core::DeploymentCanceller>,
    pub deployment_container_cleaner: Arc<dyn temps_core::DeploymentContainerCleaner>,
    pub custom_domain_service: Arc<CustomDomainService>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub template_service: Arc<TemplateService>,
    pub config_service: Arc<temps_config::ConfigService>,
    pub public_hostname_resolver: Arc<dyn temps_core::PublicHostnameResolver>,
    pub project_archive_cleaner: Arc<dyn temps_core::ProjectArchiveCleaner>,
    /// Removes a deleted project's built images from the runtimes holding
    /// them, best-effort, after its rows are gone.
    pub project_image_cleaner: Arc<dyn temps_core::ProjectImageCleaner>,
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    /// Optional checker enforcing team-based project access for human sessions.
    ///
    /// `None` when no plugin implementing this check is registered — the
    /// `project_access_guard!` macro is a strict synchronous no-op in that
    /// case, matching the behaviour of `deployment_gate` in `temps-deployments`.
    /// Resolved once in `configure_routes` via
    /// `context.get_service::<dyn temps_core::ProjectAccessChecker>()`, which
    /// is guaranteed to see all registered services because `configure_routes`
    /// runs after every plugin's `initialize_plugin_services` has completed.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// Central policy evaluator for sensitive mutations — challenges with MFA
    /// step-up when the acting user has one enrolled. Threaded into
    /// `ProjectService` on the slug-claim path (ADR 045) rather than checked
    /// in the handler, so the challenge cannot drift away from the guard it
    /// protects. See [`temps_core::SensitiveActionAuthorizer`].
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// The gate in front of the changes that can wait for a second person's
    /// approval (ADR-136): creating a project, changing its source and
    /// changing its Compose security policy.
    pub approval_gate: temps_auth::ApprovalGate,
    /// Hooks run right after the deletion fence commits and before the
    /// project's rows are deleted, so features that serve project data
    /// publicly stop doing so before cleanup starts, and features that run
    /// something for the project (functions) retire it while their rows
    /// still say what to retire. Registered by plugins; empty when none
    /// does. A failing hook fails the deletion, leaving the project fenced
    /// for a retried `DELETE`.
    pub project_deletion_hooks: Arc<temps_core::ProjectDeletionHooks>,
}

// Domain-related types
#[derive(Debug, Serialize)]
pub struct DomainInfo {
    pub id: i32,
    pub domain: String,
    pub expiration_time: Option<UtcDateTime>,
    pub last_renewed: Option<UtcDateTime>,
}

#[derive(Debug, Serialize)]
pub struct DomainEnvironment {
    pub id: i32,
    pub name: String,
    pub slug: String,
}

#[derive(Debug, Serialize)]
pub struct CustomDomainWithInfo {
    pub custom_domain: temps_entities::project_custom_domains::Model,
    pub domain_info: Option<DomainInfo>,
    pub environment: Option<DomainEnvironment>,
}

// Deployment-related types
#[derive(Debug, Serialize)]
pub struct Deployment {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment: DeploymentEnvironment,
    pub status: String,
    pub url: String,
    pub commit_hash: Option<String>,
    pub commit_message: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub created_at: UtcDateTime,
    pub screenshot_location: Option<String>,
    pub commit_author: Option<String>,
    pub commit_date: Option<UtcDateTime>,
    pub is_current: bool,
    pub message: Option<String>,
    pub pipeline: DeploymentPipeline,
}

#[derive(Debug, Serialize)]
pub struct DeploymentListResponse {
    pub deployments: Vec<Deployment>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

#[derive(Debug, Serialize)]
pub struct DeploymentDomain {
    pub id: i32,
    pub domain: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentEnvironment {
    pub id: i32,
    pub name: String,
    pub slug: String,
    pub domains: Vec<String>,
    pub main_url: String,
    pub current_deployment_id: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct DeploymentPipeline {
    pub id: i32,
    pub status: String,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub log_id: String,
    pub result: Option<serde_json::Value>,
    pub started_at: Option<UtcDateTime>,
    pub finished_at: Option<UtcDateTime>,
    pub branch_ref: Option<String>,
    pub tag_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeploymentStage {
    pub id: i32,
    pub deployment_id: i32,
    pub stage_name: String,
    pub status: String,
    pub log_file_path: String,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub started_at: Option<UtcDateTime>,
    pub finished_at: Option<UtcDateTime>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentDomainResponse {
    pub id: i32,
    pub domain: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectList {
    pub projects: Vec<ProjectResponse>,
}

/// Documentation-only schema for a project-creation environment variable.
///
/// The wire format is deserialized by [`CreateProjectEnvVar`], which also
/// accepts the legacy `["KEY", "value"]` tuple form. This struct exists so the
/// OpenAPI spec (and the generated clients) describe the preferred object form
/// with its `is_secret` flag.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectEnvVarInput {
    /// Variable name, e.g. `DATABASE_URL`
    pub key: String,
    /// Variable value. Leave empty when `generate` is set.
    #[serde(default)]
    pub value: String,
    /// Mark the variable as a secret. Secret values are encrypted at rest,
    /// masked in list responses, and revealable only through an audited,
    /// permission-checked endpoint. Defaults to `false`.
    #[serde(default)]
    pub is_secret: bool,
    /// Ask the server to generate the value (always stored as a secret)
    /// instead of sending one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate: Option<temps_environments::services::generated_value::GenerateValueRequest>,
}

/// A managed service (a database, a cache, object storage) to create with a
/// new project and link to it, so one request sets up the project and what
/// it needs. If any part of the request fails, the project and every service
/// it created are removed.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateProjectManagedService {
    /// Name of the new service; no other service may have it.
    #[schema(example = "shop-db")]
    pub name: String,
    pub service_type: temps_providers::handlers::types::CreatableServiceTypeRoute,
    pub version: Option<String>,
    /// Service-type-specific configuration, as for
    /// `POST /external-services`. Read
    /// `GET /external-services/types/{service_type}/parameters` for the
    /// schema; credentials it marks as generated may be left out.
    #[serde(default)]
    pub parameters: std::collections::HashMap<String, serde_json::Value>,
    /// Variable aliases for the service's link: app name → injected name,
    /// such as `{"DATABASE_URL": "POSTGRES_URL"}`.
    #[serde(default)]
    pub env_aliases: std::collections::BTreeMap<String, String>,
}

impl From<&CreateProjectManagedService> for crate::services::types::NewManagedService {
    fn from(service: &CreateProjectManagedService) -> Self {
        Self {
            request: temps_providers::CreateExternalServiceRequest {
                name: service.name.clone(),
                service_type: service.service_type.clone().into(),
                version: service.version.clone(),
                parameters: service.parameters.clone(),
                node_id: None,
                topology: "standalone".to_string(),
                members: Vec::new(),
            },
            env_aliases: service.env_aliases.clone(),
        }
    }
}

/// Cloudflare availability and the default used by future project creation.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CloudflareProjectCapability {
    pub configured: bool,
    pub default_enabled: bool,
    pub reason: Option<String>,
    pub setup_path: Option<String>,
    pub bunny_configured: bool,
    pub bunny_default_enabled: bool,
    pub bunny_reason: Option<String>,
    /// What a new project's apps may do in the Temps API when the creation
    /// does not say.
    pub default_deployment_api_access: DeploymentApiAccess,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateProjectRequest {
    /// Override the instance default for this new project.
    pub cloudflare_enabled: Option<bool>,
    /// Choose a delivery provider for this project. `none` disables the global default.
    pub delivery_provider: Option<String>,
    /// What the project's apps may do in the Temps API with the
    /// `TEMPS_API_TOKEN` deploys give them. Leave it out for the instance's
    /// default for new projects, which is full access unless changed. Giving any
    /// needs `deployment_tokens:write` and every permission given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_api_access: Option<SetDeploymentApiAccessRequest>,
    pub name: String,
    /// Optimistically reserved slug used by template creation to ensure the
    /// persisted project receives the URL shown during configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_slug: Option<String>,
    pub repo_name: Option<String>,
    pub repo_owner: Option<String>,
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub main_branch: String,
    #[serde(default)]
    pub preset: String,
    /// Preset-specific configuration
    ///
    /// Different presets accept different configuration options:
    /// - **Dockerfile preset**: Accepts `DockerfilePresetConfig` with `dockerfile_path` and `build_context`
    /// - **Nixpacks preset**: Accepts ordered `providers` (for example `["...", "python"]`)
    ///   and optional inline `nixpacksConfig` TOML
    /// - **Static presets** (Vite, Next.js, etc.): Accept `StaticPresetConfig` with build commands and output dir
    ///
    /// Example for Dockerfile preset:
    /// ```json
    /// {
    ///   "dockerfilePath": "docker/Dockerfile",
    ///   "buildContext": "./api"
    /// }
    /// ```
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<PresetConfigSchema>)]
    pub preset_config: Option<serde_json::Value>,
    /// Build output directory; the same setting as `preset_config.outputDir`.
    /// Rejected when the preset has no such setting or `preset_config` sets
    /// a different value.
    pub output_dir: Option<String>,
    /// Build command; the same setting as `preset_config.buildCommand`.
    /// Rejected when the preset has no such setting or `preset_config` sets
    /// a different value.
    pub build_command: Option<String>,
    /// Install command; the same setting as `preset_config.installCommand`.
    /// Rejected when the preset has no such setting or `preset_config` sets
    /// a different value.
    pub install_command: Option<String>,
    /// Environment variables to seed the default (production) environment with.
    ///
    /// Accepts objects — `{"key": "API_KEY", "value": "sk-...", "is_secret": true}`
    /// — or the legacy two-element form `["API_KEY", "sk-..."]`, which implies
    /// `is_secret: false`.
    #[schema(value_type = Option<Vec<ProjectEnvVarInput>>)]
    pub environment_variables: Option<Vec<CreateProjectEnvVar>>,
    pub automatic_deploy: Option<bool>,
    pub project_type: Option<String>,
    pub is_web_app: Option<bool>,
    #[serde(default = "default_performance_metrics")]
    pub performance_metrics_enabled: bool,
    #[serde(default)]
    pub storage_service_ids: Vec<i32>,
    /// Variable aliases for each linked storage service, keyed by service id
    /// (as a string, JSON object keys being strings): app name → injected
    /// name, such as `{"12": {"DATABASE_URL": "POSTGRES_URL"}}`. Set before
    /// the first deployment is queued.
    #[serde(default)]
    pub storage_service_env_aliases:
        std::collections::BTreeMap<i32, std::collections::BTreeMap<String, String>>,
    /// Managed services to create with the project and link to it, in one
    /// request: if a service fails to start, or a variable or link cannot be
    /// written, the project and every service created for it are removed. If
    /// a removal fails as well, the error names each project or service left
    /// behind, to delete before retrying. Needs `external_services:create` and
    /// `external_services:write`. Standalone services on this server only;
    /// create a cluster or a service on a worker node on its own and link it
    /// with `storage_service_ids`. Only accepted on creation.
    #[serde(default)]
    pub managed_services: Vec<CreateProjectManagedService>,
    pub use_default_wildcard: Option<bool>,
    pub custom_domain: Option<String>,
    pub is_public_repo: Option<bool>,
    pub git_url: Option<String>,
    pub git_provider_connection_id: Option<i32>,
    pub is_on_demand: Option<bool>,
    /// Explicit port exposed by the container.
    ///
    /// Priority order for port resolution:
    /// 1. Environment-level exposed_port (explicit override)
    /// 2. This project-level exposed_port (explicit override)
    /// 3. Image EXPOSE directive (auto-detected from built image)
    /// 4. Default: 3000
    ///
    /// Set this when the desired application port differs from the image's
    /// first EXPOSE directive (for example, an image exposing HTTP and HTTPS).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = 8080)]
    pub exposed_port: Option<i32>,
    /// Source type for deployments
    ///
    /// Determines how the project is deployed:
    /// - **git** (default): Traditional Git-based deployments - source code is pulled, built, and deployed
    /// - **docker_image**: Deploy pre-built Docker images from external registries (DockerHub, GHCR, etc.)
    /// - **static_files**: Deploy pre-built static files uploaded as tar.gz or zip bundles
    ///
    /// For `docker_image` and `static_files` source types, `repo_name` and `repo_owner` are optional.
    #[serde(default)]
    pub source_type: SourceType,
    /// `external` for an app that runs elsewhere and only sends Temps its
    /// telemetry. Temps never deploys an external project. Defaults to
    /// `hosted`.
    #[serde(default)]
    pub hosting: temps_entities::types::Hosting,
}

/// Change a project's source type to a Git-less type (docker_image /
/// static_files / manual). Switching TO `git` is done via the Git settings
/// endpoint (which also supplies the repository + provider connection).
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ChangeProjectSourceRequest {
    pub source_type: SourceType,
}

/// Whether Temps runs a project's app or only observes an app running
/// elsewhere.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct SetProjectHostingRequest {
    /// `external` stops Temps from deploying the project (deployments already
    /// running keep running until stopped); `hosted` lets it deploy again.
    pub hosting: temps_entities::types::Hosting,
}

/// Opt a project in or out of accepting deployments from a source other than
/// its configured `source_type`.
///
/// Unlike `ChangeProjectSourceRequest` this leaves `source_type` alone, so a
/// Git project keeps its repository, branch, webhook auto-deploy and
/// rollback-rebuild behaviour and merely gains the ability to also be deployed
/// from an uploaded source archive.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct SetAlternateSourcesRequest {
    /// `true` to also accept uploaded source archives, `false` to restrict the
    /// project to its configured source again.
    pub allow_alternate_sources: bool,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct TriggerPipelinePayload {
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub commit: Option<String>,
    /// Optional environment ID - if not provided, will use the project's preview environment
    pub environment_id: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct TriggerPipelineResponse {
    pub message: String,
    pub project_id: i32,
    pub environment_id: i32,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub commit: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectRecommendationsResponse {
    pub is_on_demand_recommended: bool,
    pub automatic_deploy_recommended: bool,
    pub git_provider_valid: bool,
    pub recommendations: Vec<String>,
}

fn default_performance_metrics() -> bool {
    true
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct PaginationParams {
    pub page: Option<i64>,
    pub per_page: Option<i64>,
    /// Optional case-insensitive project name or slug filter.
    pub search: Option<String>,
    /// When `true`, return only services that are not a member of any project
    /// group. Mutually exclusive with `project_group_id`.
    pub ungrouped: Option<bool>,
    /// Return only services that are members of this project group.
    /// Mutually exclusive with `ungrouped`.
    pub project_group_id: Option<i32>,
    /// The order: `last_deployed` (the default) or `created`, newest first.
    pub sort: Option<crate::services::project::ProjectOrder>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct PaginatedProjectList {
    pub projects: Vec<ProjectResponse>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProjectResponse {
    pub id: i32,
    pub slug: String,
    pub name: String,
    pub repo_name: Option<String>,
    pub repo_owner: Option<String>,
    pub directory: String,
    /// When true, deploy clones only `directory` via git sparse-checkout.
    pub pull_only_root_directory: bool,
    pub main_branch: String,
    pub preset: Option<String>,
    /// Product lifecycle classification. `service` projects are tied to a
    /// persisted, versioned template release; this is independent from the
    /// deployment transport in `source_type`.
    pub project_type: String,
    /// Bundled template slug that created this project. Clients use this to
    /// present template-specific runtime configuration instead of generic
    /// source-build controls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_slug: Option<String>,
    /// Logo from the immutable service-template release applied to this
    /// project. Clients should prefer it over a deployed site's favicon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_template_image_url: Option<String>,
    /// Exact service-template version currently applied to the project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_template_version: Option<String>,
    /// Preset-specific configuration (Dockerfile path, build context, etc.)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<PresetConfigSchema>)]
    pub preset_config: Option<serde_json::Value>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub last_deployment: Option<chrono::DateTime<chrono::Utc>>,
    pub git_provider_connection_id: Option<i32>,
    /// Git provider behind `git_provider_connection_id`: `github`,
    /// `github_app`, `gitlab`, `gitea`, `bitbucket` or `generic`. `null` when
    /// the project has no connection (public repository, Docker image or
    /// uploaded source).
    ///
    /// Clients must use this rather than guessing the host from `git_url`: a
    /// self-hosted GitLab/Gitea/Bitbucket instance can live on any domain, and
    /// a connected project may have no clone URL stored at all.
    #[schema(example = "gitlab")]
    pub git_provider_type: Option<String>,
    /// Whether this service runs a plugin, or was created to run one and has
    /// not been deployed yet. Temps reaches a plugin inside its container; the
    /// service's own address is not one people open.
    #[schema(example = false)]
    pub is_plugin: bool,
    /// Authoritative repository visibility. A missing connection alone does
    /// not imply that an incompletely configured repository is public.
    pub is_public_repo: bool,
    /// Git clone URL for the repository (used for public repos without a provider connection)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_url: Option<String>,
    /// Deployment configuration (resources, autoscaling, features)
    pub deployment_config: DeploymentConfig,
    /// Attack mode - when enabled, requires CAPTCHA verification for all project environments
    ///
    /// Kept for one release for consoles that predate Shield modes; it is
    /// true exactly when `shield_mode` is `attack`.
    pub attack_mode: bool,
    /// How Shield acts on verdicts in the project's environments (ADR 066
    /// D1); an environment can set its own.
    pub shield_mode: temps_shield::ShieldMode,
    /// Opt-in to AI summarization of metric alert notifications (NULL/false = off).
    pub ai_alert_summaries_enabled: Option<bool>,
    /// Opt-in to AI summarization of API traffic analytics (NULL/false = off).
    pub ai_api_traffic_summary_enabled: Option<bool>,
    /// Opt-in to native error-tracking source context (false = off). When on,
    /// Temps stores uploaded source files and shows source code in stack traces.
    pub error_source_context_enabled: bool,
    /// Opt-in Trivy vulnerability scanning of this project's deployed Docker
    /// images. Off by default — project owners explicitly enable it.
    pub vulnerability_scanning_enabled: bool,
    /// Where auto-capture reads source from (relative to the checkout). Null =
    /// the deployment's Docker build context.
    pub error_source_root: Option<String>,
    /// Enable automatic preview environment creation for each branch
    pub enable_preview_environments: bool,
    /// When true, newly-created preview environments default to on-demand mode
    /// (containers stop after the configured idle timeout to save resources).
    pub preview_envs_on_demand: bool,
    /// Idle timeout (seconds) for on-demand preview environments.
    pub preview_envs_idle_timeout_seconds: i32,
    /// Wake timeout (seconds) for on-demand preview environments.
    pub preview_envs_wake_timeout_seconds: i32,
    /// Source type for deployments (git, docker_image, or static_files)
    pub source_type: SourceType,
    /// Whether this project also accepts deployments from a source other than
    /// `source_type` — chiefly, whether a Git-backed project will take an
    /// uploaded source archive (`drop`). `null` or `false` means only the
    /// configured `source_type` (plus Docker images and static bundles, which
    /// every project accepts) may be deployed.
    #[schema(example = false)]
    pub allow_alternate_sources: Option<bool>,
    /// `hosted`: Temps builds and runs the app. `external`: the app runs
    /// elsewhere (Vercel, Netlify, a VPS) and only sends Temps its analytics,
    /// errors and traces; Temps never deploys it.
    pub hosting: temps_entities::types::Hosting,
    /// GitLab webhook ID installed on the connected repository.
    /// `null` when no GitLab webhook is installed (not connected to GitLab,
    /// or webhook was removed / never created).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = 42)]
    pub gitlab_webhook_id: Option<i32>,
    /// GitHub repository webhook ID Temps registered on the connected
    /// repository. Only GitHub connections that are not a GitHub App (personal
    /// access token, OAuth) get one; App connections receive pushes through the
    /// App webhook. `null` when none is installed (another provider, a GitHub
    /// App connection, or registration failed / the hook was never created).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = 512345678)]
    pub github_webhook_id: Option<i64>,
    /// ADR-027 Phase 3 opt-out: when false, this project's traces are suppressed
    /// from cross-project discovery results. Default true (consistent with the
    /// OSS global-observability model where any OtelRead holder can query any
    /// project's telemetry).
    pub cross_project_trace_sharing: bool,
    /// When true, `/api/_temps*` and `/api/otel*` requests on this project's
    /// domains go to the project's app instead of this Temps instance's
    /// console. Only for an app that is itself a Temps console or API.
    pub serves_own_temps_api: bool,
    /// Hours to retain built Docker images before nightly cleanup. Null = use the
    /// system-wide default from settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_retention_hours: Option<i32>,
    /// This project's container log ingestion budget in lines/s. Absent =
    /// the platform default (Settings → Monitoring); 0 = unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_ingest_lines_per_sec: Option<i32>,
    /// This project's container log ingestion budget in KiB/s. Absent = the
    /// platform default; 0 = unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_ingest_kib_per_sec: Option<i32>,
    /// Where this project is granted host Docker access (ADR 045), and what to
    /// set when it is granted nowhere.
    ///
    /// Populated only on the single-project detail responses — computing it
    /// costs a `nodes` query, and the list endpoints must stay cheap. `None`
    /// therefore means "not computed on this response", never "not granted";
    /// clients read `granted` from the object, not from its presence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docker_socket: Option<DockerSocketCapability>,
    /// ADR 068 D5: nobody can open the production environment's current
    /// deployment, and how to fix it. Computed on the single-project detail
    /// responses only; `null` there means there is nothing to warn about.
    #[serde(default)]
    pub reachability_warning: Option<temps_core::environment_address::ReachabilityWarning>,
    /// Each long-lived (non-preview) environment, production first, with
    /// whether it serves a deployment now and since when, so a list can say
    /// which projects are online without a call per project.
    ///
    /// Populated on the project list (`GET /projects`) only; absent on the
    /// single-project responses, where the environments endpoints say more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_status: Option<Vec<crate::services::project::EnvironmentLiveStatus>>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentDomains {
    pub domains: Vec<String>,
    pub environment_id: i32,
    pub environment_slug: String,
}

impl ProjectResponse {
    /// Attach the ADR-045 host Docker socket capability.
    ///
    /// Used by the single-project detail handlers only. Always attach it
    /// there, granted or not: an unconfigured capability must onboard the
    /// operator, not disappear from the response.
    pub fn with_docker_socket(mut self, capability: DockerSocketCapability) -> Self {
        self.docker_socket = Some(capability);
        self
    }

    /// Whether each long-lived environment serves a deployment now. Used by
    /// the project list only.
    pub fn with_environment_status(
        mut self,
        status: Vec<crate::services::project::EnvironmentLiveStatus>,
    ) -> Self {
        self.environment_status = Some(status);
        self
    }

    /// ADR 068 D5, on the single-project detail responses.
    pub fn with_reachability_warning(
        mut self,
        warning: Option<temps_core::environment_address::ReachabilityWarning>,
    ) -> Self {
        self.reachability_warning = warning;
        self
    }

    pub fn map_from_project(project: crate::services::types::Project) -> Self {
        ProjectResponse {
            id: project.id,
            slug: project.slug,
            name: project.name,
            repo_name: project.repo_name,
            repo_owner: project.repo_owner,
            directory: project.directory,
            pull_only_root_directory: project.pull_only_root_directory,
            main_branch: project.main_branch,
            preset: project.preset,
            project_type: project.project_type,
            template_slug: project.template_slug,
            service_template_image_url: project.service_template_image_url,
            service_template_version: project.service_template_version,
            preset_config: project.preset_config,
            created_at: project.created_at,
            updated_at: project.updated_at,
            last_deployment: project.last_deployment,
            git_provider_connection_id: project.git_provider_connection_id,
            git_provider_type: project.git_provider_type,
            is_plugin: project.is_plugin,
            is_public_repo: project.is_public_repo,
            git_url: project.git_url,
            attack_mode: project.attack_mode,
            shield_mode: temps_shield::ShieldMode::effective(
                None,
                &project.shield_mode,
                None,
                project.attack_mode,
            ),
            ai_alert_summaries_enabled: project.ai_alert_summaries_enabled,
            ai_api_traffic_summary_enabled: project.ai_api_traffic_summary_enabled,
            error_source_context_enabled: project.error_source_context_enabled,
            vulnerability_scanning_enabled: project.vulnerability_scanning_enabled,
            error_source_root: project.error_source_root,
            enable_preview_environments: project.enable_preview_environments,
            preview_envs_on_demand: project.preview_envs_on_demand,
            preview_envs_idle_timeout_seconds: project.preview_envs_idle_timeout_seconds,
            preview_envs_wake_timeout_seconds: project.preview_envs_wake_timeout_seconds,
            source_type: project.source_type,
            allow_alternate_sources: project.allow_alternate_sources,
            hosting: project.hosting,
            gitlab_webhook_id: project.gitlab_webhook_id,
            github_webhook_id: project.github_webhook_id,
            cross_project_trace_sharing: project.cross_project_trace_sharing,
            serves_own_temps_api: project.serves_own_temps_api,
            image_retention_hours: project.image_retention_hours,
            log_ingest_lines_per_sec: project.log_ingest_lines_per_sec,
            log_ingest_kib_per_sec: project.log_ingest_kib_per_sec,
            // Filled in by the detail handlers via `with_docker_socket`; the
            // list path deliberately leaves it unset.
            docker_socket: None,
            reachability_warning: None,
            // Filled in by the list handler via `with_environment_status`.
            environment_status: None,
            deployment_config: DeploymentConfig {
                cpu_request: project
                    .deployment_config
                    .clone()
                    .map(|c| c.cpu_request)
                    .unwrap_or(None),
                cpu_limit: project
                    .deployment_config
                    .clone()
                    .map(|c| c.cpu_limit)
                    .unwrap_or(None),
                memory_request: project
                    .deployment_config
                    .clone()
                    .map(|c| c.memory_request)
                    .unwrap_or(None),
                memory_limit: project
                    .deployment_config
                    .clone()
                    .map(|c| c.memory_limit)
                    .unwrap_or(None),
                exposed_port: project
                    .deployment_config
                    .clone()
                    .map(|c| c.exposed_port)
                    .unwrap_or(None), // Not exposed in old Project struct
                automatic_deploy: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.automatic_deploy),
                performance_metrics_enabled: project
                    .deployment_config
                    .clone()
                    .map(|c| c.performance_metrics_enabled)
                    .unwrap_or(false),
                session_recording_enabled: project
                    .deployment_config
                    .clone()
                    .map(|c| c.session_recording_enabled)
                    .unwrap_or(false), // Default for old projects
                replicas: project
                    .deployment_config
                    .clone()
                    .map(|c| c.replicas)
                    .unwrap_or(1), // Default
                security: project.deployment_config.clone().and_then(|c| c.security),
                target_nodes: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.target_nodes),
                target_labels: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.target_labels),
                anti_affinity: project
                    .deployment_config
                    .clone()
                    .map(|c| c.anti_affinity)
                    .unwrap_or(true),
                on_demand: project
                    .deployment_config
                    .clone()
                    .map(|c| c.on_demand)
                    .unwrap_or(false),
                idle_timeout_seconds: project
                    .deployment_config
                    .clone()
                    .map(|c| c.idle_timeout_seconds)
                    .unwrap_or(300),
                wake_timeout_seconds: project
                    .deployment_config
                    .clone()
                    .map(|c| c.wake_timeout_seconds)
                    .unwrap_or(30),
                request_timeout_seconds: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.request_timeout_seconds),
                sse_idle_timeout_seconds: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.sse_idle_timeout_seconds),
                websocket_idle_timeout_seconds: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.websocket_idle_timeout_seconds),
                max_concurrent_connections: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.max_concurrent_connections),
                load_balancing: project
                    .deployment_config
                    .as_ref()
                    .and_then(|c| c.load_balancing.clone()),
                health: project
                    .deployment_config
                    .as_ref()
                    .and_then(|c| c.health.clone()),
                health_check_timeout_seconds: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.health_check_timeout_seconds),
                stop_timeout_seconds: project
                    .deployment_config
                    .as_ref()
                    .and_then(|c| c.stop_timeout_seconds),
                container_exec_enabled: project
                    .deployment_config
                    .clone()
                    .map(|c| c.container_exec_enabled)
                    .unwrap_or(false),
                cross_architecture_builds: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.cross_architecture_builds),
                build_location: project
                    .deployment_config
                    .clone()
                    .and_then(|c| c.build_location),
            },
        }
    }
}

/// A custom domain to add. Unknown fields are refused, so a misspelt one is
/// an error instead of being ignored.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomDomainRequest {
    /// Hostname. Stored lower-cased and without a trailing dot
    /// (`Shop.Example.COM.` is stored as `shop.example.com`).
    #[schema(example = "shop.example.com")]
    pub domain: String,
    /// Redirect every request to this URL instead of serving the environment.
    /// `http://` or `https://`; a bare host gets `https://`.
    pub redirect_to: Option<String>,
    /// Status of the redirect: 301, 302, 303, 307 or 308. Left out, the
    /// redirect answers 301. Requires `redirect_to`.
    pub status_code: Option<i32>,
    pub branch: Option<String>,
    pub environment_id: i32,
    /// Docker Compose service this domain routes to. Only for Docker Compose
    /// projects; refused on others.
    pub service_name: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ReassignCustomDomainRequest {
    pub target_project_id: i32,
    pub target_environment_id: i32,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DomainEnvironmentResponse {
    pub id: i32,
    pub name: String,
    pub slug: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CustomDomainResponse {
    pub id: i32,
    pub project_id: i32,
    pub domain: String,
    pub domain_id: Option<i32>,
    pub environment: Option<DomainEnvironmentResponse>,
    /// Every request to the domain is redirected to this URL.
    pub redirect_to: Option<String>,
    /// Status set for the redirect. `null` with a `redirect_to` means the
    /// default: the redirect answers 301.
    pub status_code: Option<i32>,
    pub branch: Option<String>,
    pub status: String,
    pub message: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub expiration_time: Option<chrono::DateTime<chrono::Utc>>,
    pub last_renewed: Option<chrono::DateTime<chrono::Utc>>,
    /// Docker Compose service name this domain routes to
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
}

impl From<CustomDomainWithInfo> for CustomDomainResponse {
    fn from(domain_with_info: CustomDomainWithInfo) -> Self {
        let domain = domain_with_info.custom_domain;
        let domain_info = domain_with_info.domain_info;

        CustomDomainResponse {
            id: domain.id,
            project_id: domain.project_id,
            domain: domain.domain,
            domain_id: domain_info.as_ref().map(|info| info.id),
            environment: match domain_with_info.environment {
                Some(env) => Some(DomainEnvironmentResponse {
                    id: env.id,
                    name: env.name,
                    slug: env.slug,
                }),
                None => None,
            },
            redirect_to: domain.redirect_to,
            status_code: domain.status_code,
            branch: domain.branch,
            status: domain.status,
            message: domain.message,
            created_at: domain.created_at,
            updated_at: domain.updated_at,
            expiration_time: domain_info.as_ref().and_then(|info| info.expiration_time),
            last_renewed: domain_info.as_ref().and_then(|info| info.last_renewed),
            service_name: domain.service_name,
        }
    }
}

/// Result of looking a hostname up among the custom domains the caller can see.
///
/// "Not assigned to any project" is a normal state for a certificate that has
/// not been attached yet, so it is expressed as `custom_domain: null` with a
/// 200 rather than a 404. A hostname that belongs to a project the caller
/// cannot see is deliberately reported the same way.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct CustomDomainLookupResponse {
    /// The matching assignment, or `null` when the hostname is not assigned to
    /// a project environment visible to the caller.
    pub custom_domain: Option<CustomDomainResponse>,
}

impl From<Option<CustomDomainWithInfo>> for CustomDomainLookupResponse {
    fn from(value: Option<CustomDomainWithInfo>) -> Self {
        Self {
            custom_domain: value.map(CustomDomainResponse::from),
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CheckDomainConfigurationRequest {
    pub domain: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CheckDomainConfigurationResponse {
    pub is_configured: bool,
    pub message: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ManualDeploymentQuery {
    pub environment: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct UpdateDeploymentSettingsRequest {
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
}

#[derive(Serialize, Deserialize, Clone, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDeploymentConfigRequest {
    pub load_balancing: Option<temps_entities::deployment_config::LoadBalancingConfig>,
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
    /// Null clears the port override; omitted leaves it unchanged.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub exposed_port: Option<Option<i32>>,
    pub automatic_deploy: Option<bool>,
    pub performance_metrics_enabled: Option<bool>,
    pub session_recording_enabled: Option<bool>,
    pub replicas: Option<i32>,
    pub security: Option<temps_entities::deployment_config::SecurityConfig>,
    /// Build one image per architecture the eligible nodes run. Off by
    /// default; environments inherit this and may override it. Cross-builds
    /// are emulated on the control plane and substantially slower, so they are
    /// opted into rather than triggered by cluster topology.
    pub cross_architecture_builds: Option<bool>,
    /// Where source images are built: `control_plane` (the default) or
    /// `node` to move builds onto a worker node, falling back to the control
    /// plane when no worker can take the build. Environments inherit this
    /// and may override it. Absent leaves the current value unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_location: Option<temps_entities::deployment_config::BuildLocation>,
    /// Project-level default timeout for regular (non-streaming) HTTP
    /// requests, in seconds (0 = no timeout, or 1-86400). Environments may
    /// override this; always clamped to the operator's global hard ceiling
    /// regardless of what's set here. Absent leaves the current value
    /// unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout_seconds: Option<i32>,
    /// Project-level default idle timeout for Server-Sent Events streams, in
    /// seconds (0 = no timeout, or 1-86400). Environments may override this;
    /// always clamped to the operator's global hard ceiling. Absent leaves
    /// the current value unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sse_idle_timeout_seconds: Option<i32>,
    /// Project-level default idle timeout for WebSocket connections, in
    /// seconds (0 = no timeout, or 1-86400). Environments may override this;
    /// always clamped to the operator's global hard ceiling. Absent leaves
    /// the current value unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub websocket_idle_timeout_seconds: Option<i32>,
    /// Project-level default cap on concurrent in-flight requests to a
    /// single environment's upstream (0 = unlimited). Environments may
    /// override this. Absent leaves the current value unchanged. See
    /// issue #646.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_connections: Option<i32>,
    /// How long, in seconds (30-3600), a new deployment's containers may take
    /// to start and pass their readiness check before the deployment fails.
    /// Absent leaves the current value unchanged; the platform default is
    /// 300 seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check_timeout_seconds: Option<i32>,
    /// How long, in seconds (1-3600), a deployment's containers get to finish
    /// in-flight work after their stop signal (SIGTERM unless the image sets
    /// `STOPSIGNAL`) before they are killed: the previous deployment once a
    /// new one is live, and a deployment a user stops, restarts, pauses or
    /// tears down. Idle sleep and cleanup of a deployment that never went
    /// live keep 10 seconds; deleting the project removes its containers
    /// without waiting. Absent leaves the current value unchanged; the
    /// platform default is 10 seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_timeout_seconds: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<temps_core::repo_config::HealthCheckConfig>,
}

/// Complete replacement for the editable runtime of a single-container
/// service-template project. Runtime and resource fields are written to the
/// same project row in one transaction.
#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateServiceTemplateRuntimeRequest {
    pub image_ref: String,
    /// Empty means use the image's own default command.
    #[serde(default)]
    pub command: Vec<String>,
    pub health_check_path: String,
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
    pub exposed_port: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTemplateChangeKind {
    Added,
    Removed,
    Changed,
}

/// One reviewable change between the project's applied service release and
/// the current catalog release. Values contain public template metadata only;
/// project environment values and secrets never enter this response.
#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct ServiceTemplateUpgradeChange {
    pub field: String,
    pub kind: ServiceTemplateChangeKind,
    pub current: Option<String>,
    pub target: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct ServiceTemplateInstanceResponse {
    pub project_id: i32,
    pub applied: ServiceTemplateInstance,
    /// Latest release for the same service family. Absent when the catalog no
    /// longer carries the template; the applied snapshot is still usable.
    pub latest: Option<ServiceTemplateInstance>,
    /// User-safe explanation when the active catalog could not provide this
    /// service family. The applied snapshot remains authoritative and editable.
    pub catalog_error: Option<String>,
    pub upgrade_available: bool,
    /// The catalog definition changed without a version bump. Applying it is
    /// intentionally blocked because mutable releases make upgrades and
    /// rollbacks non-reproducible.
    pub catalog_drift: bool,
    pub changes: Vec<ServiceTemplateUpgradeChange>,
    /// Required target inputs that are not currently configured and cannot be
    /// filled from a template default or generator.
    pub required_configuration: Vec<EnvVarTemplate>,
    /// Managed service families that must be linked before this release can be
    /// applied. Existing links are never removed automatically.
    pub missing_services: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct UpgradeServiceTemplateRequest {
    /// Optimistic target selected from the preview. The server rejects a stale
    /// target if the catalog changes between preview and apply.
    pub target_version: String,
    /// Values for inputs introduced by the target release. Existing project
    /// values are preserved and cannot be overwritten through this endpoint.
    #[serde(default)]
    pub environment_variables: Vec<super::templates::EnvVarInput>,
}

/// Deserialize a PATCH integer field while preserving the distinction between
/// an omitted key (`None`) and an explicit JSON null (`Some(None)`).
fn deserialize_optional_optional_i32<'de, D>(
    deserializer: D,
) -> Result<Option<Option<i32>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<i32>::deserialize(deserializer)?))
}

#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct UpdateProjectSettingsRequest {
    /// Human-facing project display name. Unlike `slug` this is not part of any
    /// URL and is not required to be unique. Changing it also changes the
    /// `OTEL_SERVICE_NAME` injected into subsequent deployments.
    pub name: Option<String>,
    pub slug: Option<String>,
    pub git_provider_connection_id: Option<i32>,
    pub main_branch: Option<String>,
    pub repo_owner: Option<String>,
    pub repo_name: Option<String>,
    pub preset: Option<String>,
    pub directory: Option<String>,
    /// Enable/disable attack mode (CAPTCHA protection) for all project environments
    ///
    /// Kept for consoles that predate Shield modes: `true` sets the Shield
    /// mode to `attack`, `false` turns attack back to `log`. When
    /// `shield_mode` is also sent, `shield_mode` wins.
    pub attack_mode: Option<bool>,
    /// How Shield acts on verdicts in the project's environments (ADR 066
    /// D1): `off`, `log`, `selective` or `attack`. `attack_mode` is written
    /// to match for one release. Omit to leave it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shield_mode: Option<temps_shield::ShieldMode>,
    /// Opt in to AI summarization of metric alert notifications (ADR-021).
    pub ai_alert_summaries_enabled: Option<bool>,
    /// Opt in to AI summarization of API traffic analytics.
    pub ai_api_traffic_summary_enabled: Option<bool>,
    /// Opt in to native error-tracking source context (source-file upload +
    /// source code shown in stack traces).
    pub error_source_context_enabled: Option<bool>,
    /// Opt in to Trivy vulnerability scanning of this project's deployed Docker
    /// images (post-deployment scan + daily rescans). Off by default.
    pub vulnerability_scanning_enabled: Option<bool>,
    /// Set the auto-capture source root (relative to the checkout). Send an
    /// empty string to clear it back to the build-context default. Omit to
    /// leave unchanged.
    pub error_source_root: Option<String>,
    /// Enable automatic preview environment creation for each branch
    pub enable_preview_environments: Option<bool>,
    /// When true, newly-created preview environments default to on-demand mode.
    pub preview_envs_on_demand: Option<bool>,
    /// Idle timeout (seconds, 60..=86400) for on-demand preview environments.
    pub preview_envs_idle_timeout_seconds: Option<i32>,
    /// Wake timeout (seconds, 5..=120) for on-demand preview environments.
    pub preview_envs_wake_timeout_seconds: Option<i32>,
    /// How long (hours) to retain built Docker images before nightly cleanup removes them.
    /// Set to null to use the system default. Valid range: 1–8760.
    ///
    /// Omitting the key leaves the current value unchanged; sending an explicit
    /// `null` clears the per-project override. `skip_serializing_if` keeps the
    /// round-trip honest — re-serializing a request that omitted the key must
    /// not emit `"image_retention_hours": null`, which would mean "reset".
    #[serde(
        default,
        deserialize_with = "deserialize_optional_optional_i32",
        skip_serializing_if = "Option::is_none"
    )]
    pub image_retention_hours: Option<Option<i32>>,
    /// Container log ingestion budget for this project's containers, in
    /// lines per second (0–1,000,000). `0` lifts the limit; explicit `null`
    /// returns to the platform default; omit to leave unchanged.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_optional_i32",
        skip_serializing_if = "Option::is_none"
    )]
    pub log_ingest_lines_per_sec: Option<Option<i32>>,
    /// Same as `log_ingest_lines_per_sec`, in KiB per second (0–1,048,576).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_optional_i32",
        skip_serializing_if = "Option::is_none"
    )]
    pub log_ingest_kib_per_sec: Option<Option<i32>>,
    /// Preset-specific configuration (e.g., Dockerfile path for Docker preset)
    ///
    /// Example for Dockerfile preset:
    /// ```json
    /// {
    ///   "dockerfilePath": "docker/Dockerfile",
    ///   "buildContext": "./api"
    /// }
    /// ```
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<PresetConfigSchema>)]
    pub preset_config: Option<serde_json::Value>,
    /// ADR-027 Phase 3 opt-out: set to false to suppress this project's traces
    /// from appearing in cross-project discovery results. Default true (consistent
    /// with the OSS global-observability model). Omit to leave unchanged.
    pub cross_project_trace_sharing: Option<bool>,
    /// Send `/api/_temps*` and `/api/otel*` requests on this project's domains
    /// to the project's app instead of this Temps instance's console. Turn on
    /// only when the app is itself a Temps console or API: with it on, this
    /// instance's analytics and OpenTelemetry ingest stop receiving the
    /// project's traffic. Omit to leave unchanged.
    pub serves_own_temps_api: Option<bool>,
}

impl From<UpdateProjectSettingsRequest> for crate::services::types::UpdateProjectSettingsParams {
    fn from(request: UpdateProjectSettingsRequest) -> Self {
        Self {
            name: request.name,
            slug: request.slug,
            git_provider_connection_id: request.git_provider_connection_id,
            main_branch: request.main_branch,
            repo_owner: request.repo_owner,
            repo_name: request.repo_name,
            preset: request.preset,
            directory: request.directory,
            attack_mode: request.attack_mode,
            shield_mode: request.shield_mode,
            enable_preview_environments: request.enable_preview_environments,
            preview_envs_on_demand: request.preview_envs_on_demand,
            preview_envs_idle_timeout_seconds: request.preview_envs_idle_timeout_seconds,
            preview_envs_wake_timeout_seconds: request.preview_envs_wake_timeout_seconds,
            preset_config: request.preset_config,
            ai_alert_summaries_enabled: request.ai_alert_summaries_enabled,
            cross_project_trace_sharing: request.cross_project_trace_sharing,
            serves_own_temps_api: request.serves_own_temps_api,
            error_source_context_enabled: request.error_source_context_enabled,
            vulnerability_scanning_enabled: request.vulnerability_scanning_enabled,
            error_source_root: request.error_source_root,
            ai_api_traffic_summary_enabled: request.ai_api_traffic_summary_enabled,
            image_retention_hours: request.image_retention_hours,
            log_ingest_lines_per_sec: request.log_ingest_lines_per_sec,
            log_ingest_kib_per_sec: request.log_ingest_kib_per_sec,
            // Set by the handler from what its approval gate read.
            checked_source: Default::default(),
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateEnvironmentVariableRequest {
    pub key: String,
    pub value: String,
    pub environment_ids: Vec<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentVariableResponse {
    pub id: i32,
    pub key: String,
    pub value: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub environments: Vec<EnvironmentInfo>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentInfo {
    pub id: i32,
    pub name: String,
    pub main_url: String,
    pub current_deployment_id: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct GetEnvironmentVariablesQuery {
    pub environment_id: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentDomainResponse {
    pub id: i32,
    pub environment_id: i32,
    pub domain: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct AddEnvironmentDomainRequest {
    pub domain: String,
    pub is_primary: bool,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentVariableValueResponse {
    pub value: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct UpdateGitHubRepoRequest {
    pub repo_owner: Option<String>,
    pub repo_name: Option<String>,
    pub directory: Option<String>,
    pub preset: Option<String>,
    pub main_branch: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct UpdateGitSettingsRequest {
    pub git_provider_connection_id: Option<i32>,
    pub main_branch: String,
    pub repo_owner: String,
    pub repo_name: String,
    pub preset: Option<String>,
    pub directory: String,
    /// When true, deploy clones only `directory`. Ignored when directory is the repo root.
    #[serde(default)]
    pub pull_only_root_directory: Option<bool>,
    /// Git clone URL for public repositories
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_url: Option<String>,
    /// Whether this is a public repository (no git provider connection needed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_public_repo: Option<bool>,
    /// Preset-specific configuration (e.g., Dockerfile path for Docker preset)
    ///
    /// Example for Dockerfile preset:
    /// ```json
    /// {
    ///   "dockerfilePath": "docker/Dockerfile",
    ///   "buildContext": "./api"
    /// }
    /// ```
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<PresetConfigSchema>)]
    pub preset_config: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct UpdateAutomaticDeployRequest {
    pub automatic_deploy: bool,
}
// Add query parameters struct
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ContainerLogsQuery {
    pub start_date: Option<i64>,
    pub end_date: Option<i64>,
    pub tail: Option<String>,
}

/// Changes to a custom domain; omitted fields are kept, and a field is
/// cleared by sending it empty. Unknown fields are refused, so a misspelt one
/// is an error instead of a silent no-op.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateCustomDomainRequest {
    /// New hostname, normalised like on create (lower-cased, no trailing dot).
    pub domain: Option<String>,
    pub environment_id: Option<i32>,
    /// Redirect target; an empty string clears the redirect, and its
    /// `status_code` with it.
    pub redirect_to: Option<String>,
    /// Redirect status (301, 302, 303, 307 or 308); `null` (or `0`) clears
    /// it, and the redirect then answers 301, the default. Only valid while
    /// the domain has a `redirect_to`.
    #[serde(default, deserialize_with = "temps_core::nullable::deserialize")]
    #[schema(value_type = Option<i32>, nullable)]
    pub status_code: Option<Option<i32>>,
    /// Branch; an empty string clears it.
    pub branch: Option<String>,
    /// Docker Compose service this domain routes to (Compose projects only);
    /// an empty string clears it.
    pub service_name: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentStateResponse {
    pub id: i32,
    pub state: String,
    pub message: String,
}

// Add this new struct for the request body
#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct UpdateEnvironmentSettingsRequest {
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
    pub branch: Option<String>,
    pub replicas: Option<i32>,
}

// Add this struct for the response
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectStats {
    pub total_projects: i64,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectStatisticsResponse {
    pub total_count: i64,
    /// Whether an accessible project's deployment has reached the ready state.
    pub has_completed_deployment: bool,
}

// Add this struct with the other response types
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectVisitorStats {
    pub visitors_count: i64,
    pub visitors_change: f64,
}

// Add these new structs with the other response types
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectRevenueStats {
    pub revenue_today: f64,
    pub revenue_change: f64,
    pub currency: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectErrorStats {
    pub errors_today: i64,
    pub errors_change: f64,
}

// Add these structs with the other response types
#[derive(Serialize, Deserialize, ToSchema)]
pub struct HourlyVisitorStats {
    pub hourly_visitors: Vec<HourlyCount>,
    pub total_visitors: i64,
    pub total_change: f64,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct HourlyCount {
    pub hour: String,
    pub count: i64,
}

// Add these new response types
#[derive(Serialize, Deserialize, ToSchema)]
pub struct TotalRevenueStats {
    pub total_revenue: f64,
    pub revenue_change: f64,
    pub currency: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct TotalVisitorStats {
    pub total_visitors: i64,
    pub total_change: f64,
}

// Add this new struct for the request body
#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateEnvironmentRequest {
    pub name: String,
    pub branch: String,
}

impl From<ProjectError> for Problem {
    fn from(error: ProjectError) -> Self {
        match error {
            ProjectError::SourceRefused(refusal) => Problem::from(refusal),
            ProjectError::PipelineEnvironmentNotFound { project_id, environment_id } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Environment Not Found").with_detail(format!("Active environment {environment_id} in project {project_id} was not found")),
            ProjectError::PipelineEnvironmentLookup { project_id, environment_id, source } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Environment Lookup Failed").with_detail(format!("Failed to load environment {environment_id} in project {project_id}: {source}")),

            ProjectError::DatabaseConnectionError(reason) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(reason)
            }
            ProjectError::PipelineError(reason) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Pipeline Error")
                    .with_detail(reason)
            }
            ProjectError::NotFound(reason) => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Project Not Found")
                .with_detail(format!(
                    "The requested project could not be found: {}",
                    reason
                )),
            ProjectError::CreationNeedsSecondPerson { .. } => {
                temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
                    .type_("https://temps.sh/probs/approval-not-available")
                    .title("Approval Not Available")
                    .detail(error.to_string())
                    .value("error_code", "APPROVAL_NOT_AVAILABLE")
                    .value("action", "create_project")
                    .build()
            }
            ProjectError::GitConnectionAccess(error) => Problem::from(error),
            ProjectError::GitSourceChangedMeanwhile { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Project Changed Meanwhile")
                    .with_detail(error.to_string())
            }
            ProjectError::GitChangeInProgress { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Another Git Change In Progress")
                .with_detail(error.to_string()),
            ProjectError::GitProviderConnectionNotFound { connection_id } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Git Provider Connection Not Found")
                    .with_detail(format!(
                        "Git provider connection {} not found or not accessible",
                        connection_id
                    ))
            }

            ProjectError::DatabaseError { reason } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(reason)
            }

            ProjectError::SlugAlreadyExists(slug) => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Slug Already Exists")
                .with_detail(format!("A project with slug '{}' already exists", slug)),

            err @ ProjectError::NameAlreadyExists { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Project Name Already Exists")
                    .with_detail(err.to_string())
            }

            err @ ProjectError::SourceChangedWhileSaving { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Project Source Changed While Saving")
                    .with_detail(err.to_string())
                    .with_value("error_code", "PROJECT_SOURCE_CHANGED")
            }

            ProjectError::Clearance(refused) => Problem::from(refused),

            err @ ProjectError::SourceNeedsSecondPerson { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Change Now Needs Approval")
                    .with_detail(err.to_string())
                    .with_value("error_code", "APPROVAL_NOW_REQUIRED")
            }

            ProjectError::SlugConflict { slug } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Slug Conflict")
                .with_detail(format!(
                    "A project with slug '{}' was created concurrently. Please retry.",
                    slug
                )),

            err @ (ProjectError::EnvironmentCreationFailed { .. }
            | ProjectError::EnvVarCreationFailed { .. }
            | ProjectError::StorageLinksFailed { .. }) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Project Creation Failed")
                    .with_detail(err.to_string())
            }

            err @ ProjectError::ManagedServiceInvalid { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Managed Service")
                    .with_detail(err.to_string())
            }

            err @ (ProjectError::ManagedServiceNameTaken { .. }
            | ProjectError::ManagedServiceContainerNameTaken { .. }) => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Managed Service Name Taken")
                    .with_detail(err.to_string())
            }

            err @ ProjectError::ManagedServiceCreationFailed { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Project Creation Failed")
                    .with_detail(err.to_string())
            }

            err @ ProjectError::CreationRollbackIncomplete { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Project Creation Rollback Incomplete")
                    .with_detail(err.to_string())
            }

            err @ ProjectError::StorageAliasesOnUpdate { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Storage Aliases Are Set On The Link")
                    .with_detail(err.to_string())
            }

            ProjectError::InvalidInput(msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Input")
                .with_detail(msg),

            ProjectError::GitHubError(msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("GitHub Error")
                .with_detail(msg),

            ProjectError::PublicRepoRateLimited {
                project_id,
                project_slug,
                provider,
            } => problemdetails::new(StatusCode::TOO_MANY_REQUESTS)
                .with_title("Git Provider Rate Limit")
                .with_detail(format!(
                    "{} is rate limiting project {}. Connect this project's repository to your Git provider or retry after the limit resets.",
                    provider, project_id
                ))
                .with_value("setup_path", format!("/projects/{project_slug}/git/change-repository")),

            ProjectError::DeploymentError(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Error")
                    .with_detail(msg)
            }

            ProjectError::DeploymentCleanupFailed { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Project Runtime Cleanup Failed")
                    .with_detail(error.to_string())
            }

            ProjectError::RouteReloadFailed { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Proxy Route Reload Failed")
                    .with_detail(error.to_string())
            }

            ProjectError::DeliveryBindingsExist { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Project Has Active Domain Delivery")
                    .with_detail(error.to_string())
            }

            ProjectError::TelemetryDetachPending { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Database Maintenance Pending")
                    .with_detail(error.to_string())
            }

            ProjectError::DeleteContended { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Project Delete Conflicted")
                .with_detail(error.to_string()),

            ProjectError::Other(msg) => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail(msg),

            ProjectError::InvalidGitUrl { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Git URL")
                .with_detail(error.to_string()),

            ProjectError::DirectoryNotInRepository { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Root Directory Not In Repository")
                    .with_detail(error.to_string())
            }

            // 403, not 409: the slug is not taken, the caller is not allowed
            // to take it. An admin sending the same request succeeds.
            ProjectError::DockerSocketSlugReserved { .. } => {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title("Project Slug Reserved For Host Docker Access")
                    .with_detail(error.to_string())
            }

            // Passed through verbatim: `require_sensitive_action` already
            // built the 428 the console's step-up dialog parses (error_code,
            // action name, mfa_setup_required). Rebuilding it here would be a
            // second, drifting copy of that contract.
            ProjectError::SlugClaimStepUpRequired { problem } => *problem,

            // Also 403 and also admin-only, but a different refusal: the
            // caller may write this project, just not run code as host root
            // on its behalf.
            ProjectError::DockerSocketDeployRequiresAdmin { .. } => {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title("Host Docker Access Deployment Requires An Admin")
                    .with_detail(error.to_string())
            }

            // 403 again, and a third distinct refusal: the caller is not
            // deploying, they are changing what a later deployment will run.
            ProjectError::DockerSocketWriteRequiresAdmin { .. } => {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title("Host Docker Access Project Settings Require An Admin")
                    .with_detail(error.to_string())
            }

            ProjectError::SingleServiceUpgradeToMultiService { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Upgrade Needs The Whole App")
                    .with_detail(error.to_string())
            }
        }
    }
}

// Custom Domain Error conversions
impl From<crate::services::custom_domains::CustomDomainError> for Problem {
    fn from(error: crate::services::custom_domains::CustomDomainError) -> Self {
        use crate::services::custom_domains::CustomDomainError;

        match error {
            CustomDomainError::Database(_) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail("A database operation failed while managing custom domains")
            }
            CustomDomainError::NotFound(msg) => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Custom Domain Not Found")
                .with_detail(msg),
            CustomDomainError::ProjectNotFound { project_id } => {
                temps_core::api_problems::project_not_found(project_id)
            }
            CustomDomainError::InvalidDomain(msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Domain")
                .with_detail(msg),
            CustomDomainError::DuplicateDomain(msg) => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Duplicate Domain")
                .with_detail(msg),
            CustomDomainError::CircularRedirect(msg) => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Circular Redirect")
                    .with_detail(msg)
            }
            CustomDomainError::DeliveryBindingExists { domain_id, binding_id } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Domain delivery is configured")
                    .with_detail(format!("Custom domain {domain_id} has CDN/DNS delivery binding {binding_id}; remove the domain's delivery before deleting the domain. Removing delivery requires DNS management permissions, so ask an administrator if you do not have them"))
            }
            CustomDomainError::DeliveryBindingBlocksChange { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Domain delivery is configured")
                    .with_detail(error.to_string())
            }
            CustomDomainError::StatusCodeWithoutRedirect { .. }
            | CustomDomainError::ServiceNameRequiresCompose { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Custom Domain")
                    .with_detail(error.to_string())
            }
            CustomDomainError::InvalidRedirectStatusCode { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Redirect Status Code")
                    .with_detail(error.to_string())
            }
            CustomDomainError::InvalidRedirectUrl(msg) => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Redirect URL")
                    .with_detail(msg)
            }
            CustomDomainError::AssignmentChanged {
                domain_id,
                source_project_id,
            } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Domain Assignment Changed")
                .with_detail(format!(
                    "Custom domain {domain_id} is no longer assigned to source project {source_project_id}; refresh and try again"
                )),
            CustomDomainError::AuditIntentFailed {
                domain_id,
                source_project_id,
                target_project_id,
                ..
            } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Domain Reassignment Audit Failed")
                    .with_detail(format!(
                        "Custom domain {domain_id} could not be reassigned from project {source_project_id} to project {target_project_id} because the required audit record could not be persisted; no ownership change was made"
                    ))
            }
            CustomDomainError::EnrichmentDatabase {
                operation,
                domain_id,
                certificate_id,
                environment_id,
                ..
            } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Custom Domain Metadata Unavailable")
                .with_detail(format!(
                    "Could not {operation} for custom domain {domain_id} (certificate {certificate_id:?}, environment {environment_id})"
                )),
            CustomDomainError::ReassignmentDatabase {
                operation,
                domain_id,
                source_project_id,
                target_project_id,
                target_environment_id,
                ..
            } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Domain Reassignment Failed")
                .with_detail(format!(
                    "Database operation '{operation}' failed while reassigning custom domain {domain_id} from project {source_project_id} to project {target_project_id} environment {target_environment_id}"
                )),
            CustomDomainError::Internal(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail(msg)
            }
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ListCustomDomainsResponse {
    pub domains: Vec<CustomDomainResponse>,
    pub total: usize,
}

// Preset-related types
#[derive(Serialize, Deserialize, ToSchema)]
pub struct PresetResponse {
    /// Unique identifier slug for the preset
    pub slug: String,
    /// Display name/label for the preset
    pub label: String,
    /// Icon URL for the preset
    pub icon_url: String,
    /// Project type (server or static)
    pub project_type: String,
    /// Description of what this preset does
    pub description: String,
    /// Default port the application listens on (None for static sites)
    #[schema(example = 3000)]
    pub default_port: Option<u16>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ListPresetsResponse {
    pub presets: Vec<PresetResponse>,
    pub total: usize,
}

/// Request body for generating a Dockerfile from a preset
#[derive(Deserialize, ToSchema)]
pub struct GenerateDockerfileRequest {
    /// Package manager used by the project (npm, yarn, pnpm, bun)
    /// If not provided, defaults to npm
    #[schema(example = "npm")]
    pub package_manager: Option<String>,
    /// Custom install command (overrides preset default)
    #[schema(example = "npm ci")]
    pub install_command: Option<String>,
    /// Custom build command (overrides preset default)
    #[schema(example = "npm run build")]
    pub build_command: Option<String>,
    /// Output directory for static builds
    #[schema(example = "dist")]
    pub output_dir: Option<String>,
    /// Project name/slug used for container naming
    #[schema(example = "my-app")]
    pub project_name: Option<String>,
    /// Whether to use BuildKit cache mounts for faster builds
    #[serde(default = "default_true")]
    pub use_buildkit: bool,
}

fn default_true() -> bool {
    true
}

/// Response containing a generated Dockerfile and build arguments
#[derive(Serialize, ToSchema)]
pub struct GenerateDockerfileResponse {
    /// The generated Dockerfile content
    pub dockerfile: String,
    /// Build arguments to pass to `docker build --build-arg KEY=VALUE`
    pub build_args: std::collections::HashMap<String, String>,
    /// The preset slug used for generation
    pub preset: String,
}

/// Response for `POST /projects/{project_id}/github/reinstall-webhook`
#[derive(Serialize, ToSchema)]
pub struct ReinstallGithubWebhookResponse {
    /// The new GitHub repository hook ID that was installed.
    #[schema(example = 512345678)]
    pub hook_id: i64,
    /// Human-readable status message.
    pub message: String,
}

/// Response for `POST /projects/{project_id}/gitlab/reinstall-webhook`
#[derive(Serialize, ToSchema)]
pub struct ReinstallWebhookResponse {
    /// The new GitLab hook ID that was installed.
    pub hook_id: i32,
    /// Human-readable status message.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::custom_domains::CustomDomainError;
    use axum::response::IntoResponse;

    #[test]
    fn custom_domain_lookup_without_assignment_serializes_explicit_null() {
        let response = CustomDomainLookupResponse::from(None);
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value, serde_json::json!({ "custom_domain": null }));
    }

    #[test]
    fn custom_domain_lookup_with_assignment_wraps_the_domain() {
        let now = chrono::Utc::now();
        let model = temps_entities::project_custom_domains::Model {
            id: 7,
            project_id: 3,
            environment_id: 5,
            domain: "app.example.com".to_string(),
            redirect_to: None,
            status_code: None,
            branch: None,
            status: "active".to_string(),
            message: None,
            created_at: now,
            updated_at: now,
            certificate_id: None,
            service_name: None,
            audience: "public".to_string(),
            private_range: None,
            private_node_id: None,
            private_listener: None,
            gate: None,
            gate_allow: None,
            gate_not_before: None,
            gate_access_provider_id: None,
            gate_access_app_id: None,
            gate_access_aud: None,
            private_via: None,
            private_service: None,
            http_policy: None,
        };
        let response = CustomDomainLookupResponse::from(Some(CustomDomainWithInfo {
            custom_domain: model,
            domain_info: None,
            environment: None,
        }));
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["custom_domain"]["id"], 7);
        assert_eq!(value["custom_domain"]["domain"], "app.example.com");
    }

    #[test]
    fn external_project_request_only_needs_name() {
        let request: CreateProjectRequest = serde_json::from_value(serde_json::json!({
            "name": "External app", "source_type": "external"
        }))
        .unwrap();
        assert_eq!(request.source_type, SourceType::External);
        assert!(request.preset.is_empty());
        assert!(request.repo_name.is_none());
        assert!(request.storage_service_ids.is_empty());
    }

    #[test]
    fn public_repo_rate_limit_returns_actionable_429() {
        let problem: Problem = ProjectError::PublicRepoRateLimited {
            project_id: 42,
            project_slug: "example-app".to_string(),
            provider: "github".to_string(),
        }
        .into();

        assert_eq!(problem.status_code, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            problem.body.get("setup_path"),
            Some(&serde_json::json!(
                "/projects/example-app/git/change-repository"
            ))
        );
        assert!(problem.body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Connect this project")));
    }

    /// Issue #1350: a root directory missing from the repository is the
    /// caller's input to fix, so it is a 400 naming repository, branch and path.
    #[test]
    fn root_directory_not_in_repository_is_a_contextual_400() {
        let problem: Problem = ProjectError::DirectoryNotInRepository {
            repository: "example/monorepo".to_string(),
            branch: "main".to_string(),
            directory: "apps/apii".to_string(),
            explanation: "'apps' has no 'apii'; it contains: api, web".to_string(),
        }
        .into();

        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(
            problem.body.get("title"),
            Some(&serde_json::json!("Root Directory Not In Repository"))
        );
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        for expected in [
            "'apps/apii'",
            "example/monorepo",
            "branch 'main'",
            "'apps' has no 'apii'; it contains: api, web",
        ] {
            assert!(
                detail.contains(expected),
                "{expected} missing from: {detail}"
            );
        }
    }

    #[test]
    fn test_custom_domain_error_assignment_changed_maps_to_conflict_with_context() {
        let problem: Problem = CustomDomainError::AssignmentChanged {
            domain_id: 41,
            source_project_id: 7,
        }
        .into();

        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(
            problem.body.get("title"),
            Some(&serde_json::json!("Domain Assignment Changed"))
        );
        assert_eq!(
            problem.body.get("detail"),
            Some(&serde_json::json!(
                "Custom domain 41 is no longer assigned to source project 7; refresh and try again"
            ))
        );
        assert_eq!(problem.into_response().status(), StatusCode::CONFLICT);
    }

    #[test]
    fn image_retention_patch_distinguishes_omitted_null_and_value() {
        let omitted: UpdateProjectSettingsRequest = serde_json::from_str("{}").unwrap();
        let cleared: UpdateProjectSettingsRequest =
            serde_json::from_str(r#"{"image_retention_hours":null}"#).unwrap();
        let set: UpdateProjectSettingsRequest =
            serde_json::from_str(r#"{"image_retention_hours":72}"#).unwrap();

        assert_eq!(omitted.image_retention_hours, None);
        assert_eq!(cleared.image_retention_hours, Some(None));
        assert_eq!(set.image_retention_hours, Some(Some(72)));

        let lifted: UpdateProjectSettingsRequest =
            serde_json::from_str(r#"{"log_ingest_lines_per_sec":0,"log_ingest_kib_per_sec":null}"#)
                .unwrap();
        assert_eq!(lifted.log_ingest_lines_per_sec, Some(Some(0)));
        assert_eq!(lifted.log_ingest_kib_per_sec, Some(None));
        assert_eq!(omitted.log_ingest_lines_per_sec, None);
        let round_trip = serde_json::to_string(&omitted).unwrap();
        assert!(
            !round_trip.contains("log_ingest"),
            "an omitted override must not re-serialize as a reset: {round_trip}"
        );
    }

    /// ADR 045 refusals are 403, not 400: an admin sending the identical
    /// request succeeds, so the request itself is not malformed.
    #[test]
    fn docker_socket_refusals_map_to_forbidden_and_explain_themselves() {
        let reserved: Problem = ProjectError::DockerSocketSlugReserved {
            slug: "node-daemon".to_string(),
            change: crate::services::types::ReservedSlugChange::Claim,
        }
        .into();
        assert_eq!(reserved.status_code, StatusCode::FORBIDDEN);
        let detail = reserved
            .body
            .get("detail")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        assert!(detail.contains("ADR 045"), "{detail}");
        assert!(detail.contains("TEMPS_DOCKER_SOCKET_PROJECTS"), "{detail}");

        let deploy: Problem = ProjectError::DockerSocketDeployRequiresAdmin {
            slug: "node-daemon".to_string(),
        }
        .into();
        assert_eq!(deploy.status_code, StatusCode::FORBIDDEN);
        // The two must not read alike — one is about naming the project, the
        // other about running code inside it.
        assert_ne!(reserved.body.get("title"), deploy.body.get("title"));

        // And the third: changing what a declared project runs, without
        // deploying anything. Telling this caller to "ask an admin to deploy
        // it" would describe an operation they never attempted, and the
        // refusal has to name the field so an operator who sent a settings
        // patch with six of them can tell which one was the problem.
        let write: Problem = ProjectError::DockerSocketWriteRequiresAdmin {
            slug: "node-daemon".to_string(),
            field: "the source repository".to_string(),
        }
        .into();
        assert_eq!(write.status_code, StatusCode::FORBIDDEN);
        assert_ne!(write.body.get("title"), deploy.body.get("title"));
        assert_ne!(write.body.get("title"), reserved.body.get("title"));
        let write_detail = write
            .body
            .get("detail")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        assert!(write_detail.contains("ADR 045"), "{write_detail}");
        assert!(
            write_detail.contains("the source repository"),
            "{write_detail}"
        );
    }

    /// The step-up challenge is passed through byte for byte. Rebuilding it
    /// here would be a second, drifting copy of the contract the console's
    /// verification dialog parses.
    #[test]
    fn a_step_up_challenge_reaches_the_client_unchanged() {
        let built = temps_core::error_builder::ErrorBuilder::new(StatusCode::PRECONDITION_REQUIRED)
            .title("Additional Verification Required")
            .value("error_code", "STEP_UP_REQUIRED")
            .value("action", "claim_docker_socket_slug")
            .value("mfa_setup_required", false)
            .build();

        let problem: Problem = ProjectError::SlugClaimStepUpRequired {
            problem: Box::new(built.clone()),
        }
        .into();

        assert_eq!(problem.status_code, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(problem.body, built.body);
    }
}

#[cfg(test)]
mod health_probe_openapi_tests {
    use utoipa::OpenApi;
    #[test]
    fn health_probe_openapi_contract() {
        let doc = super::super::ApiDoc::openapi();
        let json = serde_json::to_value(&doc).unwrap();
        assert!(!json["components"]["schemas"]["HealthCheckConfig"].is_null());
        assert!(
            !json["components"]["schemas"]["UpdateDeploymentConfigRequest"]["properties"]["health"]
                .is_null()
        );
        let absent: super::UpdateDeploymentConfigRequest = serde_json::from_str("{}").unwrap();
        let cleared: super::UpdateDeploymentConfigRequest =
            serde_json::from_str(r#"{"exposedPort":null}"#).unwrap();
        assert_eq!(absent.exposed_port, None);
        assert_eq!(cleared.exposed_port, Some(None));
    }
}
