// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use crate::services::database_cron_service::DatabaseCronConfigService;
use crate::services::node_service::NodeService;
use crate::services::remote_deployment_service::RemoteDeploymentService;
use crate::services::workflow_planner::WorkflowPlanner;
use crate::services::ExternalDeploymentManager;
use crate::services::WorkflowExecutionService;
use crate::DeploymentService;
use sea_orm::DatabaseConnection;
use temps_core::AuditLogger;

pub struct AppState {
    pub deployment_service: Arc<DeploymentService>,
    pub log_service: Arc<temps_deployment_logs::LogService>,
    pub cron_service: Arc<DatabaseCronConfigService>,
    pub external_deployment_manager: Arc<ExternalDeploymentManager>,
    /// Starts on-demand screenshot captures (`take_screenshot` operation)
    /// and records their pending/completed/failed outcome.
    pub screenshot_operations: Arc<crate::services::ScreenshotOperationService>,
    pub remote_deployment_service: Arc<RemoteDeploymentService>,
    // Services for remote deployments
    pub db: Arc<DatabaseConnection>,
    pub workflow_planner: Arc<WorkflowPlanner>,
    pub workflow_executor: Arc<WorkflowExecutionService>,
    pub queue_service: Arc<dyn temps_core::JobQueue>,
    // Blob service for static bundle uploads. `None` when this process has
    // no local Docker daemon (`--profile control-plane`) or the operator
    // hasn't enabled the Blob RustFS service — falls back to local storage
    // (`data_dir`) in that case rather than failing plugin registration.
    pub blob_service: Option<Arc<temps_blob::BlobService>>,
    /// Data directory for local file storage (static bundles, etc.)
    pub data_dir: std::path::PathBuf,
    /// Image builder for importing Docker images from tarballs
    pub image_builder: Arc<dyn temps_deployer::ImageBuilder>,
    /// Audit logging service
    pub audit_service: Arc<dyn AuditLogger>,
    /// Node service for listing/getting worker nodes (UI-facing)
    pub node_service: Arc<NodeService>,
    /// Placement policy for this process, used by the node capability
    /// endpoint to answer "can anything run here?" with the same rules the
    /// deploy path applies.
    pub node_scheduler: Arc<crate::services::NodeScheduler>,
    /// Encryption service for decrypting node tokens (used by drain to stop remote containers)
    pub encryption_service: Arc<temps_core::EncryptionService>,
    /// Config service — gives drain/exit-facing handlers access to the cluster
    /// CA so CP→agent calls to `https://` nodes use mutual TLS (ADR-020 WS-2.1)
    pub config_service: Arc<temps_config::ConfigService>,
    /// Docker handle for container exec/terminal and claiming local images.
    /// Resolved lazily via `.require()` at point of use so a control-plane
    /// process (no local daemon) fails typed rather than panicking at boot.
    pub docker: Arc<temps_core::DockerHandle>,
    /// Optional gate checked before manual-deploy handlers transition a
    /// deployment to `Running` (e.g. a plugin implementing manual
    /// approvals). `None` when no such plugin is registered — deploys
    /// proceed unconditionally, matching today's behaviour. Safe to
    /// resolve once here (unlike the job processor's `DeploymentGateSlot`):
    /// `configure_routes` runs only after every plugin's
    /// `initialize_plugin_services` has completed, so a registered gate is
    /// guaranteed to already be present by this point. See
    /// [`temps_core::DeploymentGate`].
    pub deployment_gate: Option<Arc<dyn temps_core::DeploymentGate>>,
    /// Optional checker enforcing team-based project access for human sessions.
    ///
    /// `None` when no plugin implementing this check is registered — the
    /// `project_access_guard!` macro is a strict synchronous no-op in that
    /// case. Resolved once in `configure_routes` via
    /// `context.get_service::<dyn temps_core::ProjectAccessChecker>()`.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// Resolves the per-managed-domain public hostname strategy (Standard/Flat).
    pub hostname_resolver: Arc<dyn temps_core::PublicHostnameResolver>,
    /// Optional metrics store, present only when metrics collection is
    /// enabled. Serves container CPU/memory history (written by the
    /// container health monitor under `source_kind = container`).
    pub metrics_store: Option<Arc<dyn temps_metrics::MetricsStore>>,
    /// Builds and sends deploy-failure reports (redacted trace, user-edited,
    /// sent on request) -- see [`crate::services::failure_report_service`].
    pub failure_report_service: Arc<crate::services::FailureReportService>,
    /// Central policy evaluator for sensitive mutations (e.g. draining a
    /// node) -- challenges with MFA step-up when the acting user has one
    /// enrolled. See [`temps_core::SensitiveActionAuthorizer`].
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// Holds a deployment to a protected environment for a second person's
    /// approval while approvals are on (ADR-136).
    pub approval_gate: temps_auth::ApprovalGate,
}

use crate::services::types::Deployment;
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa::ToSchema;

#[derive(Deserialize, ToSchema)]
pub struct GetDeploymentsParams {
    pub page: Option<i64>,
    pub per_page: Option<i64>,
    pub environment_id: Option<i32>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ManagedEnvironmentVariablesQuery {
    /// Framework preset used to select public browser variable names.
    pub preset: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentDomainResponse {
    pub id: i32,
    pub domain: String,
}

/// Metadata for one captured (historical) container-log dump. Listed on the
/// deployment detail page so a user can pick which past container's logs to read.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentContainerLogResponse {
    pub id: i32,
    pub deployment_id: i32,
    pub container_id: String,
    pub container_name: String,
    pub service_name: Option<String>,
    pub node_id: Option<i32>,
    pub size_bytes: i64,
    pub truncated: bool,
    /// When the logs were captured (just before teardown), ISO 8601 in UTC.
    pub captured_at: chrono::DateTime<chrono::Utc>,
}

impl From<temps_entities::deployment_container_logs::Model> for DeploymentContainerLogResponse {
    fn from(m: temps_entities::deployment_container_logs::Model) -> Self {
        Self {
            id: m.id,
            deployment_id: m.deployment_id,
            container_id: m.container_id,
            container_name: m.container_name,
            service_name: m.service_name,
            node_id: m.node_id,
            size_bytes: m.size_bytes,
            truncated: m.truncated,
            captured_at: m.captured_at,
        }
    }
}

/// The list of captured container-log dumps for a deployment.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentContainerLogsListResponse {
    pub logs: Vec<DeploymentContainerLogResponse>,
}

/// A single captured container-log dump, including its full text content.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentContainerLogContentResponse {
    pub id: i32,
    pub container_name: String,
    pub service_name: Option<String>,
    pub size_bytes: i64,
    pub truncated: bool,
    pub captured_at: chrono::DateTime<chrono::Utc>,
    /// The captured plain-text log content.
    pub content: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateProjectRequest {
    pub name: String,
    pub repo_name: Option<String>,
    pub repo_owner: Option<String>,
    pub directory: String,
    pub main_branch: String,
    pub preset: String,
    pub output_dir: Option<String>,
    pub build_command: Option<String>,
    pub install_command: Option<String>,
    pub environment_variables: Option<Vec<(String, String)>>,
    pub automatic_deploy: Option<bool>,
    pub project_type: Option<String>,
    pub is_web_app: Option<bool>,
    #[serde(default = "default_performance_metrics")]
    pub performance_metrics_enabled: bool,
    pub storage_service_ids: Vec<i32>,
    pub use_default_wildcard: Option<bool>,
    pub custom_domain: Option<String>,
    pub is_public_repo: Option<bool>,
    pub git_url: Option<String>,
    pub git_provider_connection_id: Option<i32>,
    pub is_on_demand: Option<bool>,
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
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentDomains {
    pub domains: Vec<String>,
    pub environment_id: i32,
    pub environment_slug: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct TriggerPipelinePayload {
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub commit: Option<String>,
    pub environment_id: i32,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentListResponse {
    pub deployments: Vec<DeploymentResponse>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LatestDeploymentMediaResponseItem {
    pub project_id: i32,
    pub latest_attempt_status: String,
    pub url: Option<String>,
    pub screenshot_location: Option<String>,
}

impl From<crate::services::types::LatestDeploymentMedia> for LatestDeploymentMediaResponseItem {
    fn from(media: crate::services::types::LatestDeploymentMedia) -> Self {
        Self {
            project_id: media.project_id,
            latest_attempt_status: media.latest_attempt_status,
            url: media.url,
            screenshot_location: media.screenshot_location,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LatestDeploymentMediaResponse {
    /// Latest deployment media keyed by project ID. Projects with no
    /// deployments are omitted.
    pub projects: std::collections::HashMap<String, LatestDeploymentMediaResponseItem>,
}

/// Most recent deployment of a project.
///
/// A project that has never been deployed is a normal state, so it is
/// reported as `deployment: null` with a 200 instead of a 404.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct LastDeploymentResponse {
    /// The most recent deployment, or `null` when the project exists but has
    /// no deployments yet.
    pub deployment: Option<DeploymentResponse>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentResponse {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment: DeploymentEnvironmentResponse,
    pub status: String,
    pub url: String,
    pub commit_hash: Option<String>,
    pub commit_message: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub screenshot_location: Option<String>,
    pub commit_author: Option<String>,
    pub commit_date: Option<chrono::DateTime<chrono::Utc>>,
    pub is_current: bool,
    pub cancelled_reason: Option<String>,
    /// Classified cause of a failed deployment: the stage it failed in, a
    /// stable failure code, and a concrete fix. Present only when `status` is
    /// `failed` and a failure reason was recorded. Derived from
    /// `cancelled_reason` at read time, so older deployments are classified
    /// by the current classifier too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<crate::services::DeploymentFailureInfo>,
    /// Deployment configuration snapshot (CPU, memory, replicas, environment variables, etc.)
    pub deployment_config: Option<temps_entities::deployment_config::DeploymentConfigSnapshot>,
    /// Deployment metadata (build info, git event, etc.)
    pub metadata: Option<temps_entities::prelude::DeploymentMetadata>,
    /// ADR 068 D5: set on the environment's current, completed deployment
    /// when nobody can open it, with the fixes that fit this install. The
    /// deployment itself stays successful.
    #[serde(default)]
    pub reachability_warning: Option<temps_core::environment_address::ReachabilityWarning>,
    /// Whether this deployment's image runs its process as root (uid 0).
    /// Resolved once by the deploy pipeline, before any replica started,
    /// against the image's own `/etc/passwd`. `false` when the image runs as
    /// another user, its user could not be resolved, or the deployment
    /// predates the check. Advisory: a root image still deploys.
    #[serde(default)]
    pub runs_as_root: bool,
    /// The `USER` the image declares, as written (`nodejs`, `10001:10001`).
    /// `null` when it declares none (it then runs as root) or the deployment
    /// was not checked.
    #[serde(default)]
    pub image_user: Option<String>,
    /// The registry image this deployment runs, by digest
    /// (`registry.example.com/team/app@sha256:…`). A tag it was deployed by
    /// was looked up once; restarts, replicas, other nodes, rollbacks and
    /// promotions all use this. `null` for an image built or uploaded here,
    /// until the image is pulled, and for deployments older than the field.
    #[serde(default)]
    pub resolved_image: Option<String>,
    /// The digest part of `resolved_image` (`sha256:…`).
    #[serde(default)]
    pub image_digest: Option<String>,
}

// Add new struct for environment info in response
#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentEnvironmentResponse {
    pub id: i32,
    pub name: String,
    pub slug: String,
    /// Best first: the primary address (ADR 068 D4) leads when it is known.
    pub domains: Vec<String>,
    /// The environment's primary address as a URL. `null` while it is not
    /// known, or when nobody can reach the environment. One that opens only
    /// on this server's network, or on the computer Temps runs on, is given
    /// too: `primary_extent` says so.
    #[serde(default)]
    pub primary_url: Option<String>,
    /// Who can open `primary_url`: `internet`, `network` (this server's
    /// network, or a private one) or `this_computer` (the computer Temps
    /// runs on, so a link to it works in no other). `null` without a
    /// `primary_url`.
    #[serde(default)]
    pub primary_extent: Option<temps_core::environment_address::ReachExtent>,
    /// Why nobody can reach the environment; set only when Temps is sure.
    #[serde(default)]
    pub no_address_reason: Option<String>,
    /// Public URLs of this environment's Docker Compose services, one per
    /// configured public port. Empty for non-Compose projects.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_urls: Vec<ServicePublicUrl>,
}

impl DeploymentResponse {
    pub fn from_service_deployment(deployment: Deployment) -> Self {
        let failure = if deployment.status == "failed" {
            crate::services::describe_failure(
                deployment.cancelled_reason.as_deref(),
                Some(deployment.project_id),
            )
        } else {
            None
        };
        let reachability_warning = if deployment.is_current
            && matches!(deployment.status.as_str(), "completed" | "deployed")
        {
            deployment.environment.reachability_warning
        } else {
            None
        };
        Self {
            id: deployment.id,
            project_id: deployment.project_id,
            environment_id: deployment.environment_id,
            reachability_warning,
            environment: DeploymentEnvironmentResponse {
                id: deployment.environment.id,
                name: deployment.environment.name,
                slug: deployment.environment.slug,
                domains: deployment.environment.domains,
                primary_url: deployment.environment.primary_url,
                primary_extent: deployment.environment.primary_extent,
                no_address_reason: deployment.environment.no_address_reason,
                service_urls: Vec::new(),
            },
            status: deployment.status,
            url: deployment.url,
            commit_hash: deployment.commit_hash,
            commit_message: deployment.commit_message,
            branch: deployment.branch,
            tag: deployment.tag,
            created_at: deployment.created_at,
            started_at: deployment.started_at,
            finished_at: deployment.finished_at,
            screenshot_location: deployment.screenshot_location,
            commit_author: deployment.commit_author,
            commit_date: deployment.commit_date,
            is_current: deployment.is_current,
            cancelled_reason: deployment.cancelled_reason,
            failure,
            deployment_config: deployment.deployment_config,
            metadata: deployment.metadata,
            runs_as_root: deployment.runs_as_root,
            image_user: deployment.image_user,
            image_digest: deployment
                .resolved_image
                .as_deref()
                .and_then(|image| image.rsplit_once('@'))
                .map(|(_, digest)| digest.to_string()),
            resolved_image: deployment.resolved_image,
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CustomDomainRequest {
    pub domain: String,
    pub redirect_to: Option<String>,
    pub status_code: Option<i32>,
    pub branch: Option<String>,
    pub environment_id: i32,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DomainEnvironmentResponse {
    pub id: i32,
    pub name: String,
    pub slug: String,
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
pub struct UpdateProjectSettingsRequest {
    pub slug: Option<String>,
    pub git_provider_connection_id: Option<i32>,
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
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct GetEnvironmentVariablesQuery {
    pub environment_id: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentResponse {
    pub id: i32,
    pub project_id: i32,
    pub name: String,
    pub slug: String,
    pub main_url: String,
    pub current_deployment_id: Option<i32>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
    pub replicas: Option<i32>,
    pub branch: Option<String>,
}

impl From<temps_entities::environments::Model> for EnvironmentResponse {
    fn from(env: temps_entities::environments::Model) -> Self {
        Self {
            id: env.id,
            project_id: env.project_id,
            name: env.name,
            slug: env.slug,
            main_url: env.subdomain,
            current_deployment_id: env.current_deployment_id,
            created_at: env.created_at,
            updated_at: env.updated_at,
            cpu_request: env.deployment_config.as_ref().and_then(|c| c.cpu_request),
            cpu_limit: env.deployment_config.as_ref().and_then(|c| c.cpu_limit),
            memory_request: env
                .deployment_config
                .as_ref()
                .and_then(|c| c.memory_request),
            memory_limit: env.deployment_config.as_ref().and_then(|c| c.memory_limit),
            replicas: env.deployment_config.as_ref().map(|c| c.replicas),
            branch: env.branch,
        }
    }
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
    /// Optional container name to get logs from (if deployment has multiple containers)
    pub container_name: Option<String>,
    /// Include timestamps in log output (default: false)
    #[serde(default = "default_timestamps")]
    pub timestamps: bool,
    /// Follow log output in real-time (default: true for backward compatibility)
    #[serde(default = "default_follow")]
    pub follow: bool,
}

fn default_timestamps() -> bool {
    false
}

fn default_follow() -> bool {
    true
}

#[derive(Deserialize, ToSchema)]
pub struct JobLogsQuery {
    pub lines: Option<usize>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct Pipeline {
    pub id: i32,
    pub project_id: i32,
    pub status: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub commit_hash: Option<String>,
    pub commit_message: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
}

impl From<crate::services::types::Pipeline> for Pipeline {
    fn from(pipeline: crate::services::types::Pipeline) -> Self {
        Self {
            id: pipeline.id,
            project_id: pipeline.project_id,
            status: pipeline.status,
            created_at: pipeline.created_at,
            updated_at: pipeline.updated_at,
            commit_hash: pipeline.commit_sha,
            commit_message: pipeline.commit_message,
            branch: pipeline.branch_ref,
            tag: pipeline.tag_ref,
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct UpdateCustomDomainRequest {
    pub redirect_to: Option<String>,
    pub status_code: Option<i32>,
    pub branch: Option<String>,
}

/// Result of purging cached static assets.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AssetCachePurgeResponse {
    /// How many cached asset entries were removed (0 when the cache was empty).
    pub deleted: u64,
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

#[derive(Deserialize, ToSchema)]
pub struct PromoteDeploymentRequest {
    /// Target environment ID to promote the deployment to
    pub target_environment_id: i32,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentJobResponse {
    pub id: i32,
    pub deployment_id: i32,
    pub job_id: String,
    pub job_type: String,
    pub name: String,
    pub description: Option<String>,
    pub status: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub log_id: String,
    pub error_message: Option<String>,
    /// Internal workflow configuration is intentionally redacted. It can
    /// contain legacy plaintext secrets or encrypted secret envelopes.
    pub job_config: Option<serde_json::Value>,
    // `None` for an API key scoped to one environment, see
    // `for_one_environment`.
    pub outputs: Option<serde_json::Value>,
    pub dependencies: Option<serde_json::Value>,
    pub execution_order: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct FailureReportPreviewResponse {
    /// Redacted, editable draft of the failure trace. Shown in a textarea the
    /// user can edit before sending — nothing is sent without their review.
    pub redacted_log: String,
    pub error_message: Option<String>,
    /// Whether "send to Temps" should be offered. False when the operator
    /// opted out via `TEMPS_TELEMETRY`. The GitHub-issue path is unaffected.
    pub reporting_enabled: bool,
    pub failed_job_type: String,
    pub github_issue_title: String,
    pub github_issue_body: String,
}

impl From<crate::services::FailureReportPreview> for FailureReportPreviewResponse {
    fn from(preview: crate::services::FailureReportPreview) -> Self {
        Self {
            redacted_log: preview.redacted_log,
            error_message: preview.error_message,
            reporting_enabled: preview.reporting_enabled,
            failed_job_type: preview.failed_job_type,
            github_issue_title: preview.github_issue_title,
            github_issue_body: preview.github_issue_body,
        }
    }
}

#[derive(Deserialize, ToSchema)]
pub struct SendFailureReportRequest {
    /// The report text as reviewed (and possibly edited) by the user.
    pub report_text: String,
}

impl From<temps_entities::deployment_jobs::Model> for DeploymentJobResponse {
    fn from(job: temps_entities::deployment_jobs::Model) -> Self {
        Self {
            id: job.id,
            deployment_id: job.deployment_id,
            job_id: job.job_id,
            job_type: job.job_type,
            name: job.name,
            description: job.description,
            status: job.status.to_string(),
            created_at: job.created_at,
            updated_at: job.updated_at,
            started_at: job.started_at,
            finished_at: job.finished_at,
            log_id: job.log_id,
            error_message: job.error_message,
            // Job configuration is executor-internal. Returning it here would
            // expose legacy plaintext secrets and encrypted envelopes to roles
            // that only have deployment-read access.
            job_config: None,
            outputs: job.outputs,
            dependencies: job.dependencies,
            execution_order: job.execution_order,
        }
    }
}

impl DeploymentJobResponse {
    /// The job for a caller confined to one environment. A job's outputs
    /// describe where the image came from (the deployment that built it, the
    /// nodes that hold it), which can be another environment's, so they are
    /// left out as a whole rather than by a list of names that can go stale.
    /// Its texts can name the image, and with it that deployment.
    pub(crate) fn for_one_environment(self, others: &crate::jobs::OtherDeployments) -> Self {
        Self {
            outputs: None,
            description: self.description.map(|text| others.unnamed_in(&text)),
            error_message: self.error_message.map(|text| others.unnamed_in(&text)),
            ..self
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DeploymentJobsResponse {
    pub jobs: Vec<DeploymentJobResponse>,
    pub total: usize,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ContainerInfoResponse {
    #[serde(default)]
    pub container_port: Option<i32>,
    #[serde(default)]
    pub health_state: String,
    #[serde(default)]
    pub health_checked_at: Option<String>,
    #[serde(default)]
    pub health_detail: Option<String>,
    pub container_id: String,
    pub container_name: String,
    pub image_name: String,
    pub status: String,
    /// What runs this container: `docker` for a Docker container,
    /// `firecracker` for a microVM replica (`micro_vm` isolation).
    #[schema(example = "docker")]
    #[serde(default = "default_container_runtime")]
    pub runtime: String,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: String,
    /// Node name where this container is running. None for local (single-node) deployments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    /// Compose service name (e.g. "web", "redis"). None for single-container deployments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// Per-service URL for compose deployments (e.g. "https://web-myapp.localho.st").
    /// The service's first public URL when it exposes several ports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_url: Option<String>,
    /// Every public URL of this compose service, one per public port.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_urls: Vec<ServicePublicUrl>,
    /// Process exit code reported by Docker. None while still running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Human-readable reason the container exited (e.g. "OOMKilled",
    /// "Killed by SIGKILL (exit code 137)", "Exit code 1"). None while running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<String>,
    /// True when Docker's OOM killer terminated the container.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oom_killed: Option<bool>,
    /// Free-form error string from Docker's container state on exit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// When the container exited (Docker's FinishedAt). None while running.
    #[schema(example = "2025-10-12T12:16:47.609192Z")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// When the container's main process most recently started. The UI uses
    /// this for the uptime label so the count resets when a container is
    /// restarted in place. None for containers that never started.
    #[schema(example = "2025-10-12T12:15:50.000000Z")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Container restart count from Docker. The UI shows a chip when this is
    /// > 0 so a crash loop is visible without opening detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_count: Option<i64>,
    /// CPU limit in whole cores (e.g. 1.0). None when no limit is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_limit_cores: Option<f64>,
}

/// A public URL of a compose service and the container port it routes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServicePublicUrl {
    /// Compose service this URL routes to.
    #[schema(example = "web")]
    pub service: String,
    /// Container port this URL routes to.
    #[schema(example = 3000)]
    pub port: u16,
    #[schema(example = "https://web--production.localho.st")]
    pub url: String,
}

fn default_container_runtime() -> String {
    "docker".to_string()
}

impl ContainerInfoResponse {
    pub fn from_info(
        info: temps_deployer::ContainerInfo,
        node_name: Option<String>,
        service_name: Option<String>,
        service_urls: Vec<ServicePublicUrl>,
    ) -> Self {
        Self {
            container_port: info
                .ports
                .first()
                .map(|port| i32::from(port.container_port)),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            runtime: temps_deployer::container_runtime(&info.labels).to_string(),
            container_id: info.container_id,
            container_name: info.container_name,
            image_name: info.image_name,
            status: info.status.to_string(),
            created_at: info.created_at.to_rfc3339(),
            node_name,
            service_name,
            service_url: service_urls.first().map(|route| route.url.clone()),
            service_urls,
            exit_code: info.exit_code,
            exit_reason: info.exit_reason,
            oom_killed: info.oom_killed,
            error_message: info.error_message,
            finished_at: info.finished_at.map(|d| d.to_rfc3339()),
            started_at: info.started_at.map(|d| d.to_rfc3339()),
            restart_count: info.restart_count,
            cpu_limit_cores: info.cpu_limit_cores,
        }
    }
}

impl From<temps_deployer::ContainerInfo> for ContainerInfoResponse {
    fn from(info: temps_deployer::ContainerInfo) -> Self {
        Self::from_info(info, None, None, Vec::new())
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ContainerListResponse {
    pub containers: Vec<ContainerInfoResponse>,
    pub total: usize,
}

#[derive(Serialize, ToSchema)]
pub struct ContainerEnvironmentVariableValueResponse {
    pub value: String,
}

/// Detailed container information with environment variables and metrics
#[derive(Serialize, ToSchema)]
pub struct ContainerDetailResponse {
    pub id: i32,
    pub container_id: String,
    pub container_name: String,
    pub image_name: String,
    pub status: String,
    pub deployment_id: i32,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: String,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub deployed_at: String,
    #[schema(nullable = true, example = "2025-10-12T12:16:47.609192Z")]
    pub ready_at: Option<String>,
    /// Port inside the container
    pub container_port: Option<i32>,
    pub health_state: String,
    pub health_checked_at: Option<String>,
    pub health_detail: Option<String>,
    /// Port on the host machine
    #[schema(nullable = true)]
    pub host_port: Option<i32>,
    /// Environment variables (sensitive values masked)
    pub environment_variables: Vec<EnvVarResponse>,
    /// Container restart count from Docker
    #[schema(nullable = true)]
    pub restart_count: Option<i64>,
    /// Resource limits
    #[schema(nullable = true)]
    pub resource_limits: Option<ResourceLimitsResponse>,
    /// Compose service name (e.g. "web", "redis"). None for single-container deployments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// Per-service URL for compose deployments. The service's first public URL
    /// when it exposes several ports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_url: Option<String>,
    /// Every public URL of this compose service, one per public port.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_urls: Vec<ServicePublicUrl>,
    /// Process exit code reported by Docker. None while still running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Human-readable reason the container exited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<String>,
    /// True when Docker's OOM killer terminated the container.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oom_killed: Option<bool>,
    /// Free-form error string from Docker's container state on exit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// When the container exited (Docker's FinishedAt). None while running.
    #[schema(example = "2025-10-12T12:16:47.609192Z")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// When the container's main process most recently started.
    #[schema(example = "2025-10-12T12:15:50.000000Z")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// CPU limit in whole cores (e.g. 1.0). None when no limit is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_limit_cores: Option<f64>,
}

/// Environment variable with masked sensitive values
#[derive(Serialize, ToSchema)]
pub struct EnvVarResponse {
    pub key: String,
    pub value: String,
    /// Whether this is a sensitive/masked value
    pub is_masked: bool,
}

/// Container resource limits
#[derive(Serialize, ToSchema)]
pub struct ResourceLimitsResponse {
    #[schema(nullable = true)]
    pub cpu_request: Option<i32>,
    #[schema(nullable = true)]
    pub cpu_limit: Option<i32>,
    #[schema(nullable = true)]
    pub memory_request: Option<i32>,
    #[schema(nullable = true)]
    pub memory_limit: Option<i32>,
}

/// Container resource metrics (CPU, memory usage)
#[derive(Serialize, ToSchema)]
pub struct ContainerMetricsResponse {
    pub container_id: String,
    pub container_name: String,
    /// CPU usage as a multi-core percentage (Docker convention: 200 = 2 cores
    /// fully pinned). Divide by 100 to get cores used.
    pub cpu_percent: f64,
    /// CPU limit in whole cores (e.g. 1.0). None = no limit.
    #[schema(nullable = true)]
    pub cpu_limit_cores: Option<f64>,
    /// Memory usage in bytes
    pub memory_bytes: u64,
    /// Memory limit in bytes (if set)
    #[schema(nullable = true)]
    pub memory_limit_bytes: Option<u64>,
    /// Memory usage percentage (0-100) if limit is set
    #[schema(nullable = true)]
    pub memory_percent: Option<f64>,
    /// Network bytes received
    pub network_rx_bytes: u64,
    /// Network bytes transmitted
    pub network_tx_bytes: u64,
    /// Cumulative bytes read from block devices. Null when the runtime does
    /// not report it.
    #[schema(nullable = true)]
    pub block_read_bytes: Option<u64>,
    /// Cumulative bytes written to block devices. Null when the runtime does
    /// not report it.
    #[schema(nullable = true)]
    pub block_write_bytes: Option<u64>,
    /// Timestamp of metrics collection
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub timestamp: String,
}

/// Query parameters for the container metrics history endpoint.
#[derive(Deserialize, ToSchema, utoipa::IntoParams)]
pub struct ContainerMetricsHistoryQuery {
    /// Dotted metric name, e.g. `container.cpu_percent` or
    /// `container.memory_used_bytes`.
    pub metric: String,
    /// Time window: `1h`, `6h`, `24h`, or `7d` (defaults to `1h`).
    #[serde(default = "default_metrics_range")]
    pub range: String,
}

fn default_metrics_range() -> String {
    "1h".to_string()
}

/// One bucketed data point of a container resource metric time series.
#[derive(Serialize, ToSchema)]
pub struct ContainerMetricHistoryPoint {
    /// Bucket timestamp (ISO 8601 with `Z` suffix).
    #[schema(example = "2025-10-12T12:15:00+00:00")]
    pub time: String,
    /// Averaged metric value for the bucket; `null` when the container
    /// reported no sample in it (it was stopped, or the server was down), so
    /// charts show a gap instead of interpolating across it.
    pub value: Option<f64>,
}

/// One container that has ever run for an environment — current or replaced
/// by a later redeploy. `id` is the internal row ID to pass as the
/// `container_id` path segment when calling the metrics/history endpoint for
/// this specific container generation (its docker `container_id` also works
/// since the history handler now resolves either).
#[derive(Serialize, ToSchema)]
pub struct ContainerHistoryEntry {
    pub id: i32,
    pub container_id: String,
    pub container_name: String,
    #[schema(nullable = true)]
    pub service_name: Option<String>,
    pub deployment_id: i32,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub deployed_at: String,
    #[schema(nullable = true, example = "2025-10-12T12:15:47.609192Z")]
    pub finished_at: Option<String>,
    #[schema(nullable = true, example = "2025-10-12T12:15:47.609192Z")]
    pub deleted_at: Option<String>,
    /// True if this row is the environment's currently-active container
    /// (deleted_at is null) — false for containers replaced by a later
    /// redeploy.
    pub is_current: bool,
}

/// Query parameters for the environment container-history endpoint.
#[derive(Deserialize, ToSchema, utoipa::IntoParams)]
pub struct ContainerHistoryQuery {
    /// Only return containers belonging to this deployment. Omit to list
    /// containers across every deployment the environment has ever had.
    pub deployment_id: Option<i32>,
    /// Maximum number of *replaced* container rows to return, most recently
    /// replaced first (default 20, max 100). Every currently-running
    /// container is always included and does not count against this limit —
    /// it only bounds how much historical (replaced-by-redeploy) context
    /// comes back alongside them.
    pub limit: Option<u64>,
}

#[derive(Serialize, ToSchema)]
pub struct ContainerHistoryListResponse {
    pub containers: Vec<ContainerHistoryEntry>,
    /// Total number of container rows matching the filter, before `limit`
    /// was applied — lets the client show "20 of 627".
    pub total_count: u64,
}

/// Response indicating success of container state change
#[derive(Serialize, ToSchema)]
pub struct ContainerActionResponse {
    pub container_id: String,
    pub container_name: String,
    pub action: String,
    pub status: String,
    pub message: String,
}

/// Query parameters for activity graph endpoint
#[derive(Deserialize, ToSchema)]
pub struct ActivityGraphQuery {
    /// Optional project ID to filter activity
    pub project_id: Option<i32>,
    /// Optional environment ID to filter activity
    pub environment_id: Option<i32>,
    /// Number of days to include (default: 365 for last year)
    #[serde(default = "default_days")]
    pub days: i32,
}

fn default_days() -> i32 {
    365
}

/// Response for activity graph showing daily deployment activity
#[derive(Serialize, ToSchema)]
pub struct ActivityGraphResponse {
    /// Array of daily activity counts
    pub days: Vec<ActivityDay>,
    /// Total count of activities across all days
    pub total_count: i64,
    /// Date range start (YYYY-MM-DD)
    #[schema(example = "2024-01-01")]
    pub start_date: String,
    /// Date range end (YYYY-MM-DD)
    #[schema(example = "2024-12-31")]
    pub end_date: String,
}

/// Daily activity count for a single day
#[derive(Serialize, ToSchema)]
pub struct ActivityDay {
    /// Date in YYYY-MM-DD format
    #[schema(example = "2024-06-15")]
    pub date: String,
    /// Number of deployments on this day
    pub count: i64,
    /// Intensity level (0-4) for visualization
    /// 0: No activity, 1: Low (1-2), 2: Medium (3-5), 3: High (6-10), 4: Very High (11+)
    #[schema(example = 2)]
    pub level: i32,
}

#[cfg(test)]
mod health_probe_openapi_tests {
    use utoipa::OpenApi;

    #[test]
    fn health_probe_openapi_contract() {
        let doc = super::super::deployments::DeploymentsApiDoc::openapi();
        let json = serde_json::to_value(&doc).unwrap();
        for response in ["ContainerInfoResponse", "ContainerDetailResponse"] {
            let properties = &json["components"]["schemas"][response]["properties"];
            for field in [
                "container_port",
                "health_state",
                "health_checked_at",
                "health_detail",
            ] {
                assert!(
                    !properties[field].is_null(),
                    "{response}.{field} must be in OpenAPI"
                );
            }
        }
    }

    #[test]
    fn a_container_reports_docker_unless_the_plane_names_another_runtime() {
        let docker = super::ContainerInfoResponse::from(temps_deployer::ContainerInfo::default());
        assert_eq!(docker.runtime, "docker");

        let labelled = |runtime: &str| temps_deployer::ContainerInfo {
            labels: std::collections::HashMap::from([(
                temps_deployer::RUNTIME_LABEL.to_string(),
                runtime.to_string(),
            )]),
            ..Default::default()
        };
        assert_eq!(
            super::ContainerInfoResponse::from(labelled("firecracker")).runtime,
            "firecracker"
        );
        assert_eq!(
            super::ContainerInfoResponse::from(labelled("")).runtime,
            "docker",
            "an empty label is no runtime"
        );

        let doc = super::super::deployments::DeploymentsApiDoc::openapi();
        let json = serde_json::to_value(&doc).unwrap();
        assert!(
            !json["components"]["schemas"]["ContainerInfoResponse"]["properties"]["runtime"]
                .is_null(),
            "the console reads runtime from the OpenAPI client"
        );
    }
}

#[cfg(test)]
mod deployment_response_tests {
    use super::*;
    use crate::services::types::DeploymentEnvironment;

    fn deployment(runs_as_root: bool, image_user: Option<&str>) -> Deployment {
        Deployment {
            id: 7,
            project_id: 1,
            environment_id: 2,
            environment: DeploymentEnvironment {
                id: 2,
                name: "Production".to_string(),
                slug: "production".to_string(),
                domains: vec!["my-app.example.com".to_string()],
                primary_url: None,
                primary_extent: None,
                no_address_reason: None,
                reachability_warning: None,
            },
            status: "completed".to_string(),
            url: "https://my-app.example.com".to_string(),
            commit_hash: None,
            commit_message: None,
            branch: None,
            tag: None,
            created_at: chrono::Utc::now(),
            started_at: None,
            finished_at: None,
            screenshot_location: None,
            commit_author: None,
            commit_date: None,
            is_current: true,
            cancelled_reason: None,
            deployment_config: None,
            metadata: None,
            runs_as_root,
            image_user: image_user.map(str::to_string),
            resolved_image: None,
        }
    }

    #[test]
    fn the_response_reports_whether_the_image_runs_as_root() {
        let root = DeploymentResponse::from_service_deployment(deployment(true, None));
        let json = serde_json::to_value(&root).unwrap();
        assert_eq!(json["runs_as_root"], serde_json::json!(true));
        assert_eq!(json["image_user"], serde_json::Value::Null);

        let non_root =
            DeploymentResponse::from_service_deployment(deployment(false, Some("nodejs")));
        let json = serde_json::to_value(&non_root).unwrap();
        assert_eq!(json["runs_as_root"], serde_json::json!(false));
        assert_eq!(json["image_user"], serde_json::json!("nodejs"));
    }

    #[test]
    fn the_response_names_the_image_and_the_digest_a_deployment_runs() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let pinned = format!("registry.example.com:5000/team/app@{digest}");
        let mut resolved = deployment(false, None);
        resolved.resolved_image = Some(pinned.clone());
        let json =
            serde_json::to_value(DeploymentResponse::from_service_deployment(resolved)).unwrap();
        assert_eq!(json["resolved_image"], serde_json::json!(pinned));
        assert_eq!(json["image_digest"], serde_json::json!(digest));

        let unresolved = DeploymentResponse::from_service_deployment(deployment(false, None));
        assert_eq!(unresolved.resolved_image, None);
        assert_eq!(unresolved.image_digest, None);
    }

    #[test]
    fn a_response_from_an_older_server_reads_as_not_root() {
        let mut json = serde_json::to_value(DeploymentResponse::from_service_deployment(
            deployment(true, Some("0")),
        ))
        .unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("runs_as_root");
        object.remove("image_user");
        let parsed: DeploymentResponse = serde_json::from_value(json).unwrap();
        assert!(!parsed.runs_as_root);
        assert_eq!(parsed.image_user, None);
    }
}
