// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::secret_string::SecretString;
use temps_core::{AuditLogger, ProjectEnvVarsProvider};
use temps_entities::deployment_config::DeploymentConfig;
use temps_shield::ShieldMode;
use utoipa::{IntoParams, ToSchema};

use crate::services::env_var_service::EnvVarService;
use crate::services::environment_service::EnvironmentService;
use crate::services::environment_teardown::EnvironmentTeardownService;
use crate::services::secret_service::SecretService;

pub struct AppState {
    pub environment_service: Arc<EnvironmentService>,
    pub env_var_service: Arc<EnvVarService>,
    pub secret_service: Arc<SecretService>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub environment_teardown: Arc<EnvironmentTeardownService>,
    /// Optional on-demand waker for starting/stopping containers during wake/sleep.
    /// Only available when the proxy's OnDemandManager is registered.
    pub on_demand_waker: Option<Arc<dyn temps_core::OnDemandWaker>>,
    /// Optional integration env-var provider. When absent (e.g. in tests without
    /// the providers plugin) the resolved view falls back to manual vars only.
    pub integration_env_provider: Option<Arc<dyn ProjectEnvVarsProvider>>,
    /// Anonymous product telemetry reporter. Always present (may be a no-op when
    /// telemetry is disabled or the reporter crate is not loaded).
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    /// Optional checker for team-based project access (human sessions only).
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// Central policy evaluator for sensitive mutations.
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// The gate in front of changing the branch an environment deploys,
    /// which can wait for a second person's approval (ADR-136).
    pub approval_gate: temps_auth::ApprovalGate,
}

#[allow(clippy::too_many_arguments)]
pub fn create_environment_app_state(
    environment_service: Arc<EnvironmentService>,
    env_var_service: Arc<EnvVarService>,
    secret_service: Arc<SecretService>,
    audit_service: Arc<dyn AuditLogger>,
    environment_teardown: Arc<EnvironmentTeardownService>,
    on_demand_waker: Option<Arc<dyn temps_core::OnDemandWaker>>,
    integration_env_provider: Option<Arc<dyn ProjectEnvVarsProvider>>,
    telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    approval_gate: temps_auth::ApprovalGate,
) -> Arc<AppState> {
    Arc::new(AppState {
        environment_service,
        env_var_service,
        secret_service,
        audit_service,
        environment_teardown,
        on_demand_waker,
        integration_env_provider,
        telemetry,
        project_access_checker,
        sensitive_action_authorizer,
        approval_gate,
    })
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateEnvironmentVariableRequest {
    pub key: String,
    /// The value; an empty string is stored as one. Required unless
    /// `generate` asks the server to make the value instead.
    #[serde(default)]
    pub value: Option<String>,
    pub environment_ids: Vec<i32>,
    /// Include this environment variable in preview environments (default: false)
    #[serde(default = "default_include_in_preview")]
    #[schema(default = false)]
    pub include_in_preview: bool,
    /// When true the stored value is write-only: it is omitted from API
    /// responses and cannot be revealed, even by an administrator. Updates
    /// that omit the value preserve the existing ciphertext. The flag is
    /// one-way — secret vars cannot be demoted to regular vars.
    #[serde(default)]
    pub is_secret: bool,
    /// Generate the value on the server instead of sending one. The value is
    /// stored write-only and is never returned, so it is never in the
    /// browser's form state or a request log.
    #[serde(default)]
    pub generate: Option<crate::services::generated_value::GenerateValueRequest>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct UpdateEnvironmentVariableRequest {
    pub key: String,
    /// New plaintext value. `None` (omitted) keeps the existing ciphertext,
    /// which is the only way to edit a secret env var without re-typing its
    /// value (e.g. changing which environments it applies to).
    #[serde(default)]
    pub value: Option<String>,
    pub environment_ids: Vec<i32>,
    #[serde(default = "default_include_in_preview")]
    pub include_in_preview: bool,
    /// Optional secret-flag transition.
    /// - `Some(true)` promotes a regular var to a secret.
    /// - `Some(false)` is rejected if the row is already secret (one-way flag).
    /// - `None` (omitted) leaves the flag unchanged.
    #[serde(default)]
    pub is_secret: Option<bool>,
}

fn default_include_in_preview() -> bool {
    false
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentVariableResponse {
    pub id: i32,
    pub key: String,
    /// Plaintext for regular variables in create/update responses, or `"***"`
    /// in list responses. Always `None` for marked secrets. Only regular
    /// variables can be read through the audited per-variable reveal endpoint.
    pub value: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub environments: Vec<EnvironmentInfo>,
    /// Include this environment variable in preview environments
    pub include_in_preview: bool,
    /// Whether the stored value is write-only. Marked secrets always have
    /// `value: None` in API responses and cannot be revealed.
    pub is_secret: bool,
    /// Set when this regular variable's value looks like a credential and
    /// should probably be stored as a secret. Advice only: nothing is changed
    /// automatically. Absent for secrets and once dismissed.
    pub secret_suggestion: Option<SecretSuggestionResponse>,
}

/// Query of the bulk value reveal.
#[derive(Deserialize, IntoParams)]
pub struct EnvironmentVariableValuesQuery {
    /// Only the variables of this environment, as the list filters them.
    pub environment_id: Option<i32>,
}

/// Every regular variable of a project (or of one environment) with its
/// plaintext, from one audited reveal.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentVariableValuesResponse {
    /// Regular variables, in the list's order (by key, then ID).
    pub variables: Vec<RevealedEnvironmentVariableResponse>,
    /// Keys of the marked secrets in the same scope. Secrets are write-only:
    /// they are named here so a copy or a comparison knows they exist, and
    /// their values are never returned.
    pub omitted_secret_keys: Vec<String>,
}

/// A regular environment variable with its plaintext value.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct RevealedEnvironmentVariableResponse {
    pub id: i32,
    pub key: String,
    pub value: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub environments: Vec<EnvironmentInfo>,
    /// Include this environment variable in preview environments
    pub include_in_preview: bool,
}

/// Why a regular environment variable should probably be a secret.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq, Eq)]
pub struct SecretSuggestionResponse {
    pub reason: crate::services::secret_suggestion::SecretSuggestionReason,
    /// One sentence for the operator, e.g. "DATABASE_URL contains a password
    /// in its connection string".
    pub message: String,
}

impl SecretSuggestionResponse {
    pub fn for_variable(
        reason: Option<crate::services::secret_suggestion::SecretSuggestionReason>,
        key: &str,
    ) -> Option<Self> {
        reason.map(|reason| Self {
            reason,
            message: reason.message(key),
        })
    }
}

#[derive(Serialize, Deserialize, ToSchema, Clone)]
pub struct EnvironmentInfo {
    pub id: i32,
    pub name: String,
    pub main_url: String,
    pub current_deployment_id: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct GetEnvironmentVariablesQuery {
    pub environment_id: Option<i32>,
    /// Exact manual env-var row to read when it is not marked secret. Required
    /// by the dashboard so duplicate keys cannot select a different row.
    pub var_id: Option<i32>,
    /// Required by integration-value reveals to bind the plaintext response to
    /// the exact service displayed by the client.
    pub service_id: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentResponse {
    pub id: i32,
    pub project_id: i32,
    pub name: String,
    pub slug: String,
    pub main_url: String,
    /// The host label stored for this environment (e.g.
    /// `myproject-production`). This is the prefix that is combined with the
    /// platform's preview domain at request time to produce `main_url`. Edit
    /// this via the rename-subdomain endpoint, not the full URL.
    pub subdomain: String,
    pub current_deployment_id: Option<i32>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub branch: Option<String>,
    /// Indicates if this is a preview environment (auto-created per branch)
    /// For preview environments, 'branch' contains the feature branch name
    pub is_preview: bool,
    /// Deployment configuration for this environment (overrides project-level config)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_config: Option<DeploymentConfig>,
    /// When true, git pushes do NOT auto-deploy to this environment.
    /// Deployments must be promoted from another environment.
    pub protected: bool,
    /// When true, the environment's containers are currently stopped due to
    /// inactivity (on-demand mode) and will start on the next request.
    pub sleeping: bool,
    /// Per-environment CAPTCHA attack-mode override.
    /// `null` means inherit the project-level `attack_mode`; `true`/`false`
    /// explicitly enable/disable the challenge for this environment. Always
    /// serialized (NOT skipped) so the UI can distinguish `null` from `false`.
    pub attack_mode: Option<bool>,
    /// This environment's Shield mode (ADR 066 D1). `null` inherits the
    /// project's. Always serialized so the UI can tell `null` from a value.
    #[schema(required = true, nullable = true)]
    pub shield_mode: Option<ShieldMode>,
    /// Paths Shield never challenges in this environment (ADR 066 D7):
    /// `/api/*` exempts everything under `/api/`, any other entry one exact
    /// path.
    pub shield_exempt_paths: Vec<String>,
    /// Per-environment HTTP→HTTPS redirect override.
    /// `null` means inherit the proxy default (redirect only when the host has
    /// an active TLS certificate); `true` always redirects plain HTTP for this
    /// environment, `false` never does. Always serialized (NOT skipped) so the
    /// UI can distinguish `null` from `false`.
    pub force_https: Option<bool>,
    /// Last proxied request time (ISO 8601, UTC) for on-demand environments.
    /// NULL when on-demand is disabled or no traffic has been received yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Estimated time (ISO 8601, UTC) when the environment will go to sleep
    /// based on last activity + idle timeout. NULL when sleeping or on-demand disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_sleep_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Set when the settings can't be honoured as written: anti-affinity is on, but
    /// there are fewer eligible nodes than replicas, so some replicas will share a
    /// node. Deploys still go ahead. Reported when reading one environment and when
    /// saving its settings, not in lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement_warning: Option<String>,
}

impl From<temps_entities::environments::Model> for EnvironmentResponse {
    fn from(env: temps_entities::environments::Model) -> Self {
        let last_activity_at = env.last_activity_at;

        // Compute estimated sleep time: last_activity + idle_timeout
        // Only when on-demand is enabled, env is awake, and we have activity data
        let estimated_sleep_at = if !env.sleeping {
            env.deployment_config
                .as_ref()
                .filter(|dc| dc.on_demand)
                .and_then(|dc| {
                    env.last_activity_at.map(|last| {
                        last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                    })
                })
        } else {
            None
        };

        Self {
            id: env.id,
            project_id: env.project_id,
            name: env.name,
            slug: env.slug,
            main_url: env.subdomain.clone(),
            subdomain: env.subdomain,
            current_deployment_id: env.current_deployment_id,
            created_at: env.created_at,
            updated_at: env.updated_at,
            branch: env.branch,
            is_preview: env.is_preview,
            deployment_config: env.deployment_config,
            protected: env.protected,
            sleeping: env.sleeping,
            attack_mode: env.attack_mode,
            shield_mode: stored_shield_mode(env.shield_mode.as_deref()),
            shield_exempt_paths: env.shield_exempt_paths.0,
            force_https: env.force_https,
            last_activity_at,
            estimated_sleep_at,
            placement_warning: None,
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentDomainResponse {
    pub id: i32,
    pub environment_id: i32,
    pub domain: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Full URL for this domain (e.g., https://buildtolearndev-production.example.com)
    #[schema(example = "https://buildtolearndev-production.example.com")]
    pub url: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct AddEnvironmentDomainRequest {
    pub domain: String,
    pub is_primary: bool,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct EnvironmentVariableValueResponse {
    /// Plaintext for a regular manual or integration-sourced variable.
    /// Marked secret manual variables never produce this response.
    pub value: String,
}

/// Where a resolved env var comes from. Integration-sourced vars may be
/// "shadowed" by a manual entry with the same key, in which case the response
/// carries `Manual` with `overrides_service` populated so the UI can still show
/// the integration icon.
#[derive(Serialize, Deserialize, ToSchema, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResolvedEnvVarSource {
    /// Manually-defined env var. If `overrides_service` is set, this key would
    /// otherwise have been supplied by an integration — the UI should show the
    /// integration icon plus an "overridden" indicator.
    Manual {
        var_id: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        overrides_service: Option<EnvVarIntegrationInfo>,
    },
    /// Supplied by a linked external service (Postgres, Redis, S3, etc.).
    Integration { service: EnvVarIntegrationInfo },
}

#[derive(Serialize, Deserialize, ToSchema, Clone)]
pub struct EnvVarIntegrationInfo {
    pub service_id: i32,
    pub service_name: String,
    pub service_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_slug: Option<String>,
    pub service_updated_at: String,
}

/// One entry in the computed env-var view that merges manual and integration
/// sources and tags each result with its origin. `value_preview` is always
/// masked. Regular manual values and integration values can be fetched per-key
/// through an audited endpoint; marked secret manual values are write-only.
#[derive(Serialize, Deserialize, ToSchema, Clone)]
pub struct ResolvedEnvVarResponse {
    pub key: String,
    /// Masked or truncated preview. Never the raw value.
    pub value_preview: String,
    pub source: ResolvedEnvVarSource,
    /// Environments this var applies to. For integration-sourced vars this
    /// reflects every environment of the project (integrations are global).
    pub environments: Vec<EnvironmentInfo>,
    /// Whether the var would be auto-applied to preview environments.
    /// Integration vars always surface in preview; manual vars follow the flag.
    pub include_in_preview: bool,
}

/// Deserializer for `Option<Option<i32>>` that distinguishes an absent field
/// from an explicit JSON `null`:
/// - field absent → `None` (leave the column unchanged)
/// - field present with JSON `null` → `Some(None)` (clear the column → "no limit")
/// - field present with a number → `Some(Some(n))` (set to value)
///
/// Serde's standard `Option<Option<T>>` only handles absent vs. `null` at the
/// outermost level; nested `null` → `Some(None)` requires this custom impl.
fn deserialize_optional_optional_i32<'de, D>(
    deserializer: D,
) -> Result<Option<Option<i32>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // This function is only invoked when the key is *present* — serde uses the
    // field's `#[serde(default)]` (→ `None`, "leave unchanged") when the key is
    // absent. So a present JSON `null` deserializes to `Value::Null` → `Some(None)`
    // (clear → "no limit"), and a present number → `Some(Some(n))` (set).
    //
    // Deserialize the value as `serde_json::Value` (NOT `Option<Value>`): the
    // latter collapses a present `null` to `None`, losing the "clear" signal.
    let value: serde_json::Value = serde::Deserialize::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null => Ok(Some(None)),
        v => {
            let n: i32 = serde_json::from_value(v).map_err(serde::de::Error::custom)?;
            Ok(Some(Some(n)))
        }
    }
}

/// Deserializer for `Option<Option<bool>>` that distinguishes an absent field
/// from an explicit JSON `null`:
/// - field absent → `None` (leave the column unchanged)
/// - field present with JSON `null` → `Some(None)` (clear the column → inherit project)
/// - field present with a bool → `Some(Some(b))` (override for this environment)
///
/// Mirrors `deserialize_optional_optional_i32`: deserialize the value as
/// `serde_json::Value` (NOT `Option<Value>`) so a present `null` survives as the
/// "clear → inherit" signal instead of collapsing to `None` ("leave unchanged").
fn deserialize_optional_optional_bool<'de, D>(
    deserializer: D,
) -> Result<Option<Option<bool>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: serde_json::Value = serde::Deserialize::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null => Ok(Some(None)),
        v => {
            let b: bool = serde_json::from_value(v).map_err(serde::de::Error::custom)?;
            Ok(Some(Some(b)))
        }
    }
}

fn deserialize_optional_optional_build_location<'de, D>(
    deserializer: D,
) -> Result<Option<Option<temps_entities::deployment_config::BuildLocation>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Same present-`null` contract as the helpers above: `null` clears the
    // override so the environment inherits the project's build location.
    let value: serde_json::Value = serde::Deserialize::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null => Ok(Some(None)),
        v => serde_json::from_value(v)
            .map(|location| Some(Some(location)))
            .map_err(serde::de::Error::custom),
    }
}

fn deserialize_load_balancing<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<temps_entities::deployment_config::LoadBalancingConfig>>, D::Error> {
    Option::deserialize(d).map(Some)
}

fn deserialize_optional_branch<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(d).map(Some)
}

fn deserialize_optional_optional_shield_mode<'de, D>(
    deserializer: D,
) -> Result<Option<Option<ShieldMode>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Same present-`null` contract as the helpers above: `null` makes the
    // environment inherit the project's mode.
    Option::<ShieldMode>::deserialize(deserializer).map(Some)
}

/// The mode an environment row stores, `None` when it inherits. The column
/// has a CHECK constraint, so an unknown value only means a newer binary
/// wrote it; it reads as inherit rather than failing the response.
pub fn stored_shield_mode(value: Option<&str>) -> Option<ShieldMode> {
    value.and_then(ShieldMode::parse)
}

fn deserialize_optional_optional_health<'de, D>(
    deserializer: D,
) -> Result<Option<Option<temps_core::repo_config::HealthCheckConfig>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<temps_core::repo_config::HealthCheckConfig>::deserialize(deserializer).map(Some)
}

#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct UpdateEnvironmentSettingsRequest {
    /// Null restores project inheritance; an object replaces the routing policy.
    #[serde(
        default,
        deserialize_with = "deserialize_load_balancing",
        skip_serializing_if = "Option::is_none"
    )]
    pub load_balancing: Option<Option<temps_entities::deployment_config::LoadBalancingConfig>>,
    /// Deploy-time probe override. Null restores project inheritance; omitted leaves it unchanged.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_optional_health",
        skip_serializing_if = "Option::is_none"
    )]
    pub health: Option<Option<temps_core::repo_config::HealthCheckConfig>>,
    #[serde(default)]
    pub health_check_timeout_seconds: Option<i32>,
    /// Override how long, in seconds (1-3600), this environment's containers
    /// get to finish in-flight work after their stop signal (SIGTERM unless
    /// the image sets `STOPSIGNAL`) before they are killed: the previous
    /// deployment once a new one is live, and a deployment a user stops,
    /// restarts, pauses or tears down. Idle sleep and cleanup of a deployment
    /// that never went live keep 10 seconds; deleting the project removes its
    /// containers without waiting. Absent leaves the current value
    /// unchanged. Send JSON `null` to clear the override (inherit the project
    /// value, else 10 seconds).
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub stop_timeout_seconds: Option<Option<i32>>,
    /// Minimum (request) CPU in microcores. Send JSON `null` to clear (no request).
    /// Absent leaves the current value unchanged.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub cpu_request: Option<Option<i32>>,
    /// Maximum (limit) CPU in microcores. Send JSON `null` to clear → "no limit".
    /// Absent leaves the current value unchanged.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub cpu_limit: Option<Option<i32>>,
    /// Minimum (request) memory in MB. Send JSON `null` to clear (no request).
    /// Absent leaves the current value unchanged.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub memory_request: Option<Option<i32>>,
    /// Maximum (limit) memory in MB. Send JSON `null` to clear → "no limit".
    /// Absent leaves the current value unchanged.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub memory_limit: Option<Option<i32>>,
    /// Absent preserves the tracked branch; null explicitly clears it.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_branch",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch: Option<Option<String>>,
    pub replicas: Option<i32>,
    /// Port exposed by the container (overrides project-level port for this environment)
    ///
    /// Priority order for port resolution:
    /// 1. Image EXPOSE directive (auto-detected from built image)
    /// 2. This environment-level exposed_port (overrides project setting)
    /// 3. Project-level exposed_port (fallback)
    /// 4. Default: 3000
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = 8080)]
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub exposed_port: Option<Option<i32>>,
    /// Enable/disable automatic deployments for this environment
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic_deploy: Option<bool>,
    /// Enable/disable performance metrics collection
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_metrics_enabled: Option<bool>,
    /// Enable/disable session recording
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_recording_enabled: Option<bool>,
    /// Allow or refuse running commands and opening a terminal in this
    /// environment's containers (`.../containers/{container_id}/exec` and
    /// `.../terminal`). Off by default. Changing it requires the
    /// `containers:exec` permission as well as `environments:write`, and is
    /// audit-logged. Absent leaves it unchanged.
    // Presence is tracked apart from the value: `None` = absent, `Some(None)`
    // = sent as JSON `null`, `Some(Some(b))` = set. The handler requires
    // `containers:exec` whenever the field is present, `null` included, and
    // the service then treats `null` as "leave it as it is". With a plain
    // `Option<bool>` a `null` collapsed into "absent" and skipped the check.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_optional_bool",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<bool>, example = true)]
    pub container_exec_enabled: Option<Option<bool>>,
    /// Security configuration for this environment (overrides project-level settings)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<temps_entities::deployment_config::SecurityConfig>,
    /// Optional list of node IDs to deploy to (overrides project-level setting).
    /// Send an empty list to clear the environment-level override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_nodes: Option<Vec<i32>>,
    /// Label selector for node-based scheduling (overrides project-level setting).
    /// Send an empty object to clear the environment-level override.
    /// Same key with array value -> OR, different keys -> AND.
    /// Example: `{"region": ["us", "asia"], "gpu": "true"}`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_labels: Option<serde_json::Value>,
    /// Anti-affinity: spread replicas across different nodes.
    /// When enabled, the scheduler avoids placing two replicas of the same
    /// environment on the same node. Defaults to `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anti_affinity: Option<bool>,
    /// Build one image per architecture the eligible nodes run (overrides the
    /// project-level setting). Off by default: cross-architecture builds are
    /// emulated on the control plane and substantially slower, so they are
    /// opted into per environment rather than triggered by cluster topology.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cross_architecture_builds: Option<bool>,
    /// Where this environment's source images are built (overrides the
    /// project-level setting): `control_plane` or `node`. Send JSON `null`
    /// to inherit the project's setting; absent leaves it unchanged.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_optional_build_location",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<temps_entities::deployment_config::BuildLocation>)]
    pub build_location: Option<Option<temps_entities::deployment_config::BuildLocation>>,
    /// When true, git pushes do NOT auto-deploy to this environment.
    /// Deployments must be promoted from another environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected: Option<bool>,
    /// Per-environment CAPTCHA attack-mode override (tri-state):
    /// - absent → leave the current override unchanged
    /// - JSON `null` → clear the override (inherit the project-level setting)
    /// - `true`/`false` → override the project setting for this environment
    ///
    /// Kept for consoles that predate Shield modes: `true` sets the Shield
    /// mode to `attack`, `false` leaves attack, `null` inherits both. When
    /// `shield_mode` is also sent, `shield_mode` wins.
    #[serde(default, deserialize_with = "deserialize_optional_optional_bool")]
    pub attack_mode: Option<Option<bool>>,
    /// This environment's Shield mode (ADR 066 D1), tri-state:
    /// - absent → leave it unchanged
    /// - JSON `null` → inherit the project's mode (and its attack mode)
    /// - `off`, `log`, `selective` or `attack` → use this mode here
    ///
    /// `attack_mode` is written to match for one release, so older consoles
    /// keep reading the right value.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_optional_shield_mode",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<ShieldMode>)]
    pub shield_mode: Option<Option<ShieldMode>>,
    /// Paths Shield never challenges here (ADR 066 D7), replacing the stored
    /// list: `/api/*` exempts everything under `/api/`, anything else one
    /// exact path; at most 64. Omit to leave them unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shield_exempt_paths: Option<Vec<String>>,
    /// Per-environment HTTP→HTTPS redirect override (tri-state):
    /// - absent → leave the current override unchanged
    /// - JSON `null` → clear the override (inherit the proxy default, which
    ///   redirects only when the host has an active TLS certificate)
    /// - `true` → always redirect plain HTTP to HTTPS for this environment,
    ///   even when no local certificate exists (TLS terminated upstream)
    /// - `false` → never redirect this environment, even when a certificate does
    ///   exist
    ///
    /// Requests under `/.well-known/acme-challenge/` are never redirected
    /// regardless of this setting, so ACME HTTP-01 validation always completes.
    #[serde(default, deserialize_with = "deserialize_optional_optional_bool")]
    pub force_https: Option<Option<bool>>,
    /// Enable on-demand mode (scale-to-zero). Containers are stopped after
    /// idle_timeout_seconds of no traffic and started on the next request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_demand: Option<bool>,
    /// Seconds of inactivity before stopping containers (60-86400). Default: 300.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_seconds: Option<i32>,
    /// Max seconds to wait for containers to start on wake (5-120). Default: 30.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_timeout_seconds: Option<i32>,
    /// Override the proxy's timeout for regular (non-streaming) HTTP requests
    /// to this environment, in seconds (0 = no timeout, or 1-86400). Always clamped to the
    /// operator's global hard ceiling regardless of what's set here.
    /// Absent leaves the current value unchanged. Send JSON `null` to clear
    /// the override (inherit the project/global default).
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub request_timeout_seconds: Option<Option<i32>>,
    /// Override the proxy's idle timeout for Server-Sent Events streams to
    /// this environment, in seconds (0 = no timeout, or 1-86400). Always clamped to the
    /// operator's global hard ceiling. Absent leaves the current value
    /// unchanged. Send JSON `null` to clear the override.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub sse_idle_timeout_seconds: Option<Option<i32>>,
    /// Override the proxy's idle timeout for WebSocket connections to this
    /// environment, in seconds (0 = no timeout, or 1-86400). Always clamped to the operator's
    /// global hard ceiling. Absent leaves the current value unchanged. Send
    /// JSON `null` to clear the override.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub websocket_idle_timeout_seconds: Option<Option<i32>>,
    /// Override the proxy's cap on concurrent in-flight requests to this
    /// environment's upstream (0 = unlimited). Absent leaves the current
    /// value unchanged. Send JSON `null` to clear the override (inherit
    /// the project/global default). See issue #646.
    #[serde(default, deserialize_with = "deserialize_optional_optional_i32")]
    pub max_concurrent_connections: Option<Option<i32>>,
    /// Set a password to protect this environment. The proxy will show an HTML
    /// password form before allowing access. The password is bcrypt-hashed
    /// server-side and never stored in plaintext.
    /// Send an empty string to remove password protection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<SecretString>,
}

/// Request to rename an environment's auto-managed subdomain.
///
/// The subdomain is the host label inserted in front of the platform's
/// preview domain (e.g. `myapp` in `myapp.preview.temps.sh`). Renaming
/// replaces the previous subdomain entirely — the old hostname stops
/// resolving immediately after this request succeeds.
#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct UpdateEnvironmentSubdomainRequest {
    /// New subdomain label. Must be a DNS-safe slug (lowercase letters,
    /// digits, and hyphens, 1-63 characters). The value is slugified
    /// server-side, so casing and disallowed characters are normalized.
    #[schema(example = "myapp")]
    pub subdomain: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateEnvironmentRequest {
    pub name: String,
    pub branch: String,
    /// If true, set this environment as the preview environment for the project
    #[serde(default)]
    pub set_as_preview: bool,
}

/// Request to create a new project secret.
///
/// Project secrets are mounted into the container as files under
/// `/run/secrets/<KEY>` as a read-only mount, instead of as environment
/// variables, so they do not appear in `docker inspect`.
/// Values are always encrypted at rest and never returned in plaintext from
/// the API after create. Distinct from agent secrets (global `/settings/secrets`).
#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateProjectSecretRequest {
    /// Identifier for the secret. Becomes the filename at `/run/secrets/<KEY>`.
    /// Must start with a letter or underscore and contain only A-Z, a-z, 0-9, _.
    pub key: String,
    /// Plaintext value, <= 1 MiB.
    pub value: String,
    #[serde(default)]
    pub environment_ids: Vec<i32>,
    /// Include this secret in preview environments (default: false).
    #[serde(default = "default_include_in_preview")]
    #[schema(default = false)]
    pub include_in_preview: bool,
    /// Docker Compose services allowed to read this secret, by compose
    /// service name. Empty (the default) delivers it to every service in the
    /// stack, which is how secrets behaved before scoping existed.
    ///
    /// Ignored by non-Compose presets: those deploy a single container, which
    /// always receives every secret in scope for its environment.
    #[serde(default)]
    pub compose_services: Vec<String>,
}

/// Request to update a project secret. Every field is optional, and a field
/// that is left out (or `null`) keeps its stored value: rotating only the
/// `value` keeps the secret's environments, preview flag and compose services
/// exactly as they are.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct UpdateProjectSecretRequest {
    /// New plaintext value, <= 1 MiB. Omit to keep the existing value.
    #[serde(default)]
    pub value: Option<String>,
    /// Replaces the environments the secret applies to. Omit to keep the
    /// current environments. Bindings to deleted environments are always
    /// kept, so an empty list applies the secret to every environment of the
    /// project only when it has none; a secret still bound to a deleted
    /// environment stays limited to it.
    #[serde(default)]
    pub environment_ids: Option<Vec<i32>>,
    /// Whether preview environments receive the secret. Omit to keep the
    /// current setting.
    #[serde(default)]
    pub include_in_preview: Option<bool>,
    /// Replaces the Docker Compose services allowed to read this secret, by
    /// compose service name. An empty list delivers it to every service in
    /// the stack. Omit to keep the current services.
    ///
    /// Ignored by non-Compose presets: those deploy a single container, which
    /// always receives every secret in scope for its environment.
    #[serde(default)]
    pub compose_services: Option<Vec<String>>,
}

/// Project secret metadata. There is deliberately no `value` field — secret
/// plaintext is never returned after creation. Callers that need the value
/// must read it from the mounted file inside the container.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ProjectSecretResponse {
    pub id: i32,
    pub project_id: i32,
    pub key: String,
    pub include_in_preview: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub environments: Vec<ProjectSecretEnvironmentInfo>,
    /// Compose services this secret is restricted to. Empty means every
    /// service in the stack.
    pub compose_services: Vec<String>,
}

#[derive(Serialize, Deserialize, ToSchema, Clone)]
pub struct ProjectSecretEnvironmentInfo {
    pub id: i32,
    pub name: String,
    pub main_url: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct GetProjectSecretsQuery {
    pub environment_id: Option<i32>,
    /// Page number, starting at 1 (default 1).
    pub page: Option<u64>,
    /// Items per page (default 20, max 100).
    pub page_size: Option<u64>,
}

impl GetProjectSecretsQuery {
    pub fn page(&self) -> temps_core::PageQuery {
        temps_core::PageQuery {
            page: self.page,
            page_size: self.page_size,
        }
    }
}

impl From<crate::services::SecretWithEnvironments> for ProjectSecretResponse {
    fn from(secret: crate::services::SecretWithEnvironments) -> Self {
        Self {
            id: secret.id,
            project_id: secret.project_id,
            key: secret.key,
            include_in_preview: secret.include_in_preview,
            created_at: secret.created_at,
            updated_at: secret.updated_at,
            environments: secret
                .environments
                .into_iter()
                .map(|env| ProjectSecretEnvironmentInfo {
                    id: env.id,
                    name: env.name,
                    main_url: env.main_url,
                })
                .collect(),
            compose_services: secret.compose_services,
        }
    }
}

temps_core::paginated_response!(
    /// One page of a project's secrets (metadata only), newest first.
    ProjectSecretList,
    ProjectSecretResponse
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_balancing_distinguishes_inheritance_reset_and_override() {
        let absent: UpdateEnvironmentSettingsRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.load_balancing, None);
        let reset: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"load_balancing":null}"#).unwrap();
        assert_eq!(reset.load_balancing, Some(None));
        let explicit: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"load_balancing":{"strategy":"round_robin"}}"#).unwrap();
        assert_eq!(explicit.load_balancing, Some(Some(Default::default())));
    }

    #[test]
    fn env_var_preview_inclusion_requires_explicit_opt_in() {
        let omitted: CreateEnvironmentVariableRequest = serde_json::from_str(
            r#"{"key":"DATABASE_URL","value":"redacted","environment_ids":[1]}"#,
        )
        .unwrap();
        let enabled: CreateEnvironmentVariableRequest = serde_json::from_str(
            r#"{"key":"DATABASE_URL","value":"redacted","environment_ids":[1],"include_in_preview":true}"#,
        )
        .unwrap();

        assert!(!omitted.include_in_preview);
        assert!(enabled.include_in_preview);
    }

    #[test]
    fn project_secret_preview_inclusion_requires_explicit_opt_in() {
        let omitted: CreateProjectSecretRequest =
            serde_json::from_str(r#"{"key":"API_TOKEN","value":"redacted","environment_ids":[1]}"#)
                .unwrap();
        let enabled: CreateProjectSecretRequest = serde_json::from_str(
            r#"{"key":"API_TOKEN","value":"redacted","environment_ids":[1],"include_in_preview":true}"#,
        )
        .unwrap();

        assert!(!omitted.include_in_preview);
        assert!(enabled.include_in_preview);
    }

    #[test]
    fn project_secret_update_leaves_omitted_scope_fields_unset() {
        let value_only: UpdateProjectSecretRequest =
            serde_json::from_str(r#"{"value":"rotated"}"#).unwrap();
        assert_eq!(value_only.value.as_deref(), Some("rotated"));
        assert_eq!(value_only.environment_ids, None);
        assert_eq!(value_only.include_in_preview, None);
        assert_eq!(value_only.compose_services, None);

        let explicit: UpdateProjectSecretRequest = serde_json::from_str(
            r#"{"environment_ids":[],"include_in_preview":false,"compose_services":[]}"#,
        )
        .unwrap();
        assert_eq!(explicit.value, None);
        assert_eq!(explicit.environment_ids, Some(vec![]));
        assert_eq!(explicit.include_in_preview, Some(false));
        assert_eq!(explicit.compose_services, Some(vec![]));
    }

    /// The four resource fields must distinguish three JSON states so the UI's
    /// "No limit" action (which sends `null`) actually clears the stored value
    /// instead of being treated as "leave unchanged".
    #[test]
    fn resource_fields_distinguish_absent_null_and_value() {
        // Field absent → None (leave unchanged)
        let absent: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"branch":"main"}"#).unwrap();
        assert_eq!(absent.cpu_limit, None);
        assert_eq!(absent.memory_limit, None);

        // Field present as JSON null → Some(None) (clear → "no limit")
        let cleared: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"cpu_limit":null,"memory_limit":null}"#).unwrap();
        assert_eq!(cleared.cpu_limit, Some(None));
        assert_eq!(cleared.memory_limit, Some(None));

        // Field present with a number → Some(Some(n)) (set)
        let set: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"cpu_limit":2000000,"memory_request":128}"#).unwrap();
        assert_eq!(set.cpu_limit, Some(Some(2_000_000)));
        assert_eq!(set.memory_request, Some(Some(128)));
        // memory_limit was absent in that payload
        assert_eq!(set.memory_limit, None);
    }

    /// `attack_mode` is a tri-state override (`Option<Option<bool>>`) so the UI
    /// can leave it unchanged (absent), clear it to inherit the project setting
    /// (JSON `null`), or override it (true/false). Each JSON state must map to a
    /// distinct value, mirroring the resource fields above.
    /// `shield_mode` has the same tri-state shape: absent leaves it, `null`
    /// inherits the project's, a name sets it, anything else is refused.
    #[test]
    fn shield_mode_distinguishes_absent_null_and_value() {
        let absent: UpdateEnvironmentSettingsRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.shield_mode, None);
        assert_eq!(absent.shield_exempt_paths, None);
        let inherit: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"shield_mode":null}"#).unwrap();
        assert_eq!(inherit.shield_mode, Some(None));
        let selective: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"shield_mode":"selective","shield_exempt_paths":["/api/*"]}"#)
                .unwrap();
        assert_eq!(selective.shield_mode, Some(Some(ShieldMode::Selective)));
        assert_eq!(
            selective.shield_exempt_paths,
            Some(vec!["/api/*".to_string()])
        );
        assert!(serde_json::from_str::<UpdateEnvironmentSettingsRequest>(
            r#"{"shield_mode":"loud"}"#
        )
        .is_err());
    }

    #[test]
    fn attack_mode_distinguishes_absent_null_and_value() {
        // Field absent → None (leave unchanged)
        let absent: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"branch":"main"}"#).unwrap();
        assert_eq!(absent.attack_mode, None);

        // Field present as JSON null → Some(None) (clear → inherit project)
        let cleared: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"attack_mode":null}"#).unwrap();
        assert_eq!(cleared.attack_mode, Some(None));

        // Field present as true → Some(Some(true)) (override on)
        let enabled: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"attack_mode":true}"#).unwrap();
        assert_eq!(enabled.attack_mode, Some(Some(true)));

        // Field present as false → Some(Some(false)) (override off)
        let disabled: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"attack_mode":false}"#).unwrap();
        assert_eq!(disabled.attack_mode, Some(Some(false)));
    }

    /// `build_location` is tri-state too: `null` must clear the override so
    /// the environment follows the project again, which a plain `Option`
    /// could not express once an environment had pinned a location.
    #[test]
    fn build_location_distinguishes_absent_null_and_value() {
        use temps_entities::deployment_config::BuildLocation;

        let absent: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"branch":"main"}"#).unwrap();
        assert_eq!(absent.build_location, None);

        let cleared: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"build_location":null}"#).unwrap();
        assert_eq!(cleared.build_location, Some(None));

        let node: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"build_location":"node"}"#).unwrap();
        assert_eq!(node.build_location, Some(Some(BuildLocation::Node)));

        let control_plane: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"build_location":"control_plane"}"#).unwrap();
        assert_eq!(
            control_plane.build_location,
            Some(Some(BuildLocation::ControlPlane))
        );

        assert!(
            serde_json::from_str::<UpdateEnvironmentSettingsRequest>(
                r#"{"build_location":"somewhere"}"#
            )
            .is_err(),
            "an unknown location must be rejected, not silently ignored"
        );
    }

    /// `force_https` is the same tri-state shape as `attack_mode`. The `null`
    /// case matters most here: clearing the override must restore the proxy's
    /// certificate-driven default rather than pinning the environment to
    /// "never redirect", which is what a plain `Option<bool>` would have done.
    #[test]
    fn force_https_distinguishes_absent_null_and_value() {
        // Field absent → None (leave unchanged)
        let absent: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"branch":"main"}"#).unwrap();
        assert_eq!(absent.force_https, None);

        // Field present as JSON null → Some(None) (clear → inherit proxy default)
        let cleared: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"force_https":null}"#).unwrap();
        assert_eq!(cleared.force_https, Some(None));

        // Field present as true → Some(Some(true)) (always redirect)
        let enabled: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"force_https":true}"#).unwrap();
        assert_eq!(enabled.force_https, Some(Some(true)));

        // Field present as false → Some(Some(false)) (never redirect)
        let disabled: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"force_https":false}"#).unwrap();
        assert_eq!(disabled.force_https, Some(Some(false)));
    }

    /// `force_https` and `attack_mode` are independent overrides — updating one
    /// must not implicitly clear the other.
    #[test]
    fn force_https_and_attack_mode_are_independent() {
        let only_force: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"force_https":true}"#).unwrap();
        assert_eq!(only_force.force_https, Some(Some(true)));
        assert_eq!(only_force.attack_mode, None);

        let only_attack: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"attack_mode":true}"#).unwrap();
        assert_eq!(only_attack.attack_mode, Some(Some(true)));
        assert_eq!(only_attack.force_https, None);
    }
}

#[cfg(test)]
mod health_probe_openapi_tests {
    use utoipa::OpenApi;
    #[test]
    fn health_probe_override_distinguishes_missing_null_and_replacement() {
        use super::UpdateEnvironmentSettingsRequest;
        let absent: UpdateEnvironmentSettingsRequest = serde_json::from_str("{}").unwrap();
        let cleared: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"health":null}"#).unwrap();
        let replaced: UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"health":{"type":"process"}}"#).unwrap();
        assert_eq!(absent.health, None);
        assert_eq!(cleared.health, Some(None));
        assert!(serde_json::to_value(&absent)
            .unwrap()
            .get("health")
            .is_none());
        assert!(serde_json::to_value(&cleared).unwrap()["health"].is_null());
        assert_eq!(
            replaced.health.unwrap().unwrap().probe_type.as_deref(),
            Some("process")
        );
    }

    #[test]
    fn health_probe_openapi_contract() {
        let doc = super::super::ApiDoc::openapi();
        let json = serde_json::to_value(&doc).unwrap();
        assert!(!json["components"]["schemas"]["HealthCheckConfig"].is_null());
        assert!(
            !json["components"]["schemas"]["UpdateEnvironmentSettingsRequest"]["properties"]
                ["health"]
                .is_null()
        );
        let absent: super::UpdateEnvironmentSettingsRequest = serde_json::from_str("{}").unwrap();
        let cleared: super::UpdateEnvironmentSettingsRequest =
            serde_json::from_str(r#"{"exposed_port":null}"#).unwrap();
        assert_eq!(absent.exposed_port, None);
        assert_eq!(cleared.exposed_port, Some(None));
    }
}
