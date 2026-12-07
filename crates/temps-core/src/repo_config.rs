// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Repository Configuration (.temps.yaml)
//!
//! Central definition for the .temps.yaml configuration file format
//! that can be placed in user repositories to configure deployment behavior.

use serde::{Deserialize, Serialize};

/// Complete configuration structure for .temps.yaml
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TempsConfig {
    /// Durable workflows started once after this deployment becomes live.
    /// Inputs identify the project, environment and deployment; at most 16 names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deployment_workflows: Vec<String>,

    /// Cron job configurations
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<Vec<CronJobConfig>>,

    /// Build configuration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildConfig>,

    /// Environment variables to inject at build/runtime
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<std::collections::HashMap<String, String>>,

    /// Health check configuration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthCheckConfig>,

    /// Agent configurations (alternative to .temps/agents/*.yaml files)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentYamlConfig>>,

    /// Workflow configurations (alternative to .temps/workflows/*.yaml files)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflows: Option<Vec<WorkflowYamlConfig>>,

    /// Error-tracking source-context capture configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_context: Option<SourceContextConfig>,

    /// Metric alert rules to reconcile after each deployment.
    ///
    /// Only `static` detection (threshold comparisons) is supported from YAML in
    /// v1; `anomaly`, `forecast`, `outlier`, and `auto_watch` detectors are
    /// UI/API-only for now. Rules are upserted by name, scoped to the
    /// `(project, environment)` pair that was deployed. A rule present in the DB
    /// for that environment but absent from `.temps.yaml` is **disabled** (not
    /// deleted) so alert history and evaluator state are preserved.
    ///
    /// Example:
    /// ```yaml
    /// alerts:
    ///   - name: High error rate
    ///     metric: http.server.errors
    ///     aggregation: rate
    ///     condition: "> 0.05"
    ///     window: 5m
    ///     for: 2m
    ///     severity: warning
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alerts: Option<Vec<MetricAlertYamlConfig>>,
}

/// `.temps.yaml` `sourceContext` block — controls which source the
/// error-tracking auto-capture job uploads. All fields optional; when absent
/// the job defaults to the deployment's Docker build context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceContextConfig {
    /// Directory to capture source from, relative to the repository root.
    /// Overrides the default (the Docker build context).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,

    /// File extensions to include (without the dot). Overrides the built-in
    /// source-code extension set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
}

/// Cron job configuration.
///
/// Two modes (ADR-055 §14):
///
/// - **http** (`path`): a GET to `path` on the environment's running
///   deployment, as before;
/// - **job** (`command`): `command` runs in a new container from the
///   environment's current deployment image, with the environment's
///   variables, until it exits. Kubernetes CronJob semantics apply:
///   `concurrency_policy`, `starting_deadline_seconds`, `retry_limit`,
///   `timeout_seconds` and `ttl_seconds_after_finished`.
///
/// ```yaml
/// cron:
///   - path: /api/cron/cleanup          # http
///     schedule: "0 * * * *"
///   - name: nightly-report             # job
///     command: ["bin/report", "--yesterday"]
///     schedule: "0 3 * * *"
///     concurrency_policy: forbid
///     retry_limit: 2
///     timeout_seconds: 1800
///   - workflow: send-digest            # workflow (ADR-106)
///     input: { "period": "weekly" }
///     schedule: "0 8 * * 1"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CronJobConfig {
    /// HTTP path to invoke (`http` mode). Leave it out for a `job`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,

    /// Cron schedule in standard cron format
    /// Format: "minute hour day month weekday"
    /// Example: "0 0 * * *" (daily at midnight)
    pub schedule: String,

    /// Optional name/description for the cron job. For a `job`, it is also
    /// what identifies the cron between deployments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// `job` mode: the argv to run in the environment's image. It replaces
    /// the image's command; the image's entrypoint is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,

    /// `workflow` mode: the durable workflow each occurrence starts a run of.
    /// Leave out `path` and `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,

    /// `workflow` mode: the input every run gets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,

    /// `job` and `workflow` modes: what a run does while the previous one is
    /// still active. Default `forbid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_policy: Option<CronConcurrencyPolicy>,

    /// `job` and `workflow` modes: a run that cannot start within this many
    /// seconds of its scheduled time is skipped instead of started late.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starting_deadline_seconds: Option<u32>,

    /// `job` mode: attempts after the first when a run fails. Default 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_limit: Option<u32>,

    /// `job` mode: maximum run time, after which the run is stopped and
    /// failed. Default one hour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,

    /// `job` mode: how long a finished run's container (and its logs) is
    /// kept. Default ten minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds_after_finished: Option<u32>,
}

impl CronJobConfig {
    /// Whether this entry is a `job` (it has a `command`).
    pub fn is_job(&self) -> bool {
        self.command.is_some()
    }

    /// Whether this entry starts a workflow (it has a `workflow`).
    pub fn is_workflow(&self) -> bool {
        self.workflow.is_some()
    }

    /// Names of the fields only a `job` runs with, for refusing them on a
    /// `workflow` entry.
    pub fn run_only_fields(&self) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if self.retry_limit.is_some() {
            fields.push("retry_limit");
        }
        if self.timeout_seconds.is_some() {
            fields.push("timeout_seconds");
        }
        if self.ttl_seconds_after_finished.is_some() {
            fields.push("ttl_seconds_after_finished");
        }
        fields
    }

    /// Names of the `job`-only fields this entry sets, for refusing them on
    /// an `http` entry.
    pub fn job_only_fields(&self) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if self.concurrency_policy.is_some() {
            fields.push("concurrency_policy");
        }
        if self.starting_deadline_seconds.is_some() {
            fields.push("starting_deadline_seconds");
        }
        if self.retry_limit.is_some() {
            fields.push("retry_limit");
        }
        if self.timeout_seconds.is_some() {
            fields.push("timeout_seconds");
        }
        if self.ttl_seconds_after_finished.is_some() {
            fields.push("ttl_seconds_after_finished");
        }
        fields
    }
}

/// What a `job` cron run does while the previous run is still active
/// (Kubernetes CronJob `concurrencyPolicy`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CronConcurrencyPolicy {
    /// Start it anyway: runs overlap.
    Allow,
    /// Skip it: the active run finishes first.
    #[default]
    Forbid,
    /// Stop the active run and start this one.
    Replace,
}

impl CronConcurrencyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            CronConcurrencyPolicy::Allow => "allow",
            CronConcurrencyPolicy::Forbid => "forbid",
            CronConcurrencyPolicy::Replace => "replace",
        }
    }

    /// Parses the stored value; anything unknown is `forbid`, the safe
    /// choice.
    pub fn from_stored(value: &str) -> Self {
        match value {
            "allow" => CronConcurrencyPolicy::Allow,
            "replace" => CronConcurrencyPolicy::Replace,
            _ => CronConcurrencyPolicy::Forbid,
        }
    }
}

/// Build configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildConfig {
    /// Custom Dockerfile path (relative to repository root)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,

    /// Build context path (relative to repository root)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,

    /// Build arguments to pass to Docker build
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<std::collections::HashMap<String, String>>,

    /// Install command (overrides preset detection)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_command: Option<String>,

    /// Build command (overrides preset detection)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_command: Option<String>,

    /// Output directory for static builds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,

    /// Variables to pass as build arguments even though the Dockerfile
    /// declares them where Docker keeps the value in the final image's
    /// metadata, readable by anyone who can pull the image. Without this, a
    /// control-plane build withholds them.
    ///
    /// Prefer a BuildKit secret mount, which needs no opt-in:
    /// `RUN --mount=type=secret,id=NAME,env=NAME ...`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_build_args: Option<Vec<String>>,
}

/// Health check configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub struct HealthCheckConfig {
    /// Probe kind. Unset selects HTTP for a declared port, process otherwise.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub probe_type: Option<String>,
    /// Continuous running window for a process probe, in seconds.
    pub stable_for: u64,
    /// Argument vector executed directly inside the container (no implicit shell).
    pub command: Vec<String>,
    /// HTTP path for health checks
    pub path: String,

    /// Expected HTTP status code (default: 200)
    #[serde(default = "default_health_status")]
    pub status: u16,

    /// Interval between health checks in seconds (default: 30)
    #[serde(default = "default_health_interval")]
    pub interval: u64,

    /// Timeout for health check requests in seconds (default: 5)
    #[serde(default = "default_health_timeout")]
    pub timeout: u64,

    /// Number of consecutive failures before marking unhealthy (default: 3)
    #[serde(default = "default_health_retries")]
    pub retries: u32,
}

impl Default for HealthCheckConfig {
    fn default() -> Self {
        Self {
            probe_type: None,
            stable_for: 15,
            command: Vec::new(),
            path: "/".to_string(),
            status: default_health_status(),
            interval: default_health_interval(),
            timeout: default_health_timeout(),
            retries: default_health_retries(),
        }
    }
}

impl HealthCheckConfig {
    pub fn kind(&self, has_port: bool) -> &str {
        self.probe_type
            .as_deref()
            .unwrap_or(if has_port { "http" } else { "process" })
    }

    /// Validate before running a gate; malformed settings must never skip health.
    pub fn validate(&self) -> Result<(), String> {
        match self.probe_type.as_deref() {
            None | Some("http" | "tcp" | "process" | "exec") => {}
            Some(kind) => {
                return Err(format!(
                    "Unsupported health.type '{kind}'; choose http, tcp, process or exec"
                ))
            }
        }
        if self.interval == 0 || self.interval > 3600 || self.timeout == 0 || self.timeout > 300 {
            return Err(
                "Health interval must be 1-3600 seconds and timeout must be 1-300 seconds"
                    .to_string(),
            );
        }
        if self
            .probe_type
            .as_deref()
            .is_none_or(|kind| kind == "process")
            && self.stable_for == 0
        {
            return Err("health.stable_for must be at least one second".to_string());
        }
        if self.kind(true) == "exec"
            && (self.command.is_empty() || self.command[0].trim().is_empty())
        {
            return Err(
                "health.type: exec requires a nonempty command argument vector".to_string(),
            );
        }
        if self.kind(true) == "http" && !self.path.starts_with('/') {
            return Err("health.path must start with '/'".to_string());
        }
        Ok(())
    }
}

fn default_health_status() -> u16 {
    200
}

fn default_health_interval() -> u64 {
    30
}

fn default_health_timeout() -> u64 {
    5
}

fn default_health_retries() -> u32 {
    3
}

// ── Agent YAML config ─────────────────────────────────────────────────────────

/// Agent YAML configuration from .temps/agents/*.yaml
///
/// Field naming follows Claude Managed Agents conventions where possible:
/// - `model` = AI model/harness to use (maps to `provider` internally)
/// - `system` = system prompt (alias for `prompt`)
/// - `tools` = inline tool definitions
/// - `mcp_servers` = slugs referencing project-level MCP server definitions
/// - `skills` = slugs referencing project-level skill definitions
///
/// Example:
/// ```yaml
/// name: error-fixer
/// description: Fixes production errors automatically
/// model: claude_cli               # or: opencode, codex_cli
/// system: |
///   You are a production error fixer.
///   Analyze the error and create a fix.
/// on:
///   error:
///     new_issue: true
/// mcp_servers: [github, sentry]
/// skills: [code-review, testing]
/// tools:
///   - type: web_search
/// deliverable: pull_request
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentYamlConfig {
    /// Required. Human-readable name for the agent.
    pub name: String,
    /// A description of what the agent does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Trigger configuration — when this agent runs.
    #[serde(default)]
    pub on: AgentTriggers,
    /// System prompt that defines the agent's behavior and persona.
    /// Supports template variables like `{{error_type}}`, `{{error_message}}`.
    /// Alias: `prompt` (for backward compatibility).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Legacy alias for `system`. If both are set, `system` takes precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// AI provider to use. Values: `claude_cli` (default), `opencode`, `codex_cli`.
    /// Alias: `provider` (for backward compatibility). If `model` is set, it takes precedence.
    /// NOTE: historically this field overloaded as both provider id and model id.
    /// Prefer `ai_provider` + `ai_model` going forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Legacy alias for `model`. `None` means "use the platform default".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Preferred model identifier for the CLI (e.g. "sonnet", "opus", "gpt-6.2-sol").
    /// NULL means: let the CLI pick its default. This is independent from `provider` —
    /// the provider decides which CLI runs; `ai_model` picks the model inside that CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_model: Option<String>,
    /// Clean provider identifier (preferred over legacy `provider`/`model`).
    /// Values: `claude_cli`, `opencode`, `codex_cli`. If set, takes precedence over
    /// both `model` and `provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_provider: Option<String>,
    /// Maximum number of AI turns before the agent stops.
    #[serde(default = "default_max_turns")]
    pub max_turns: i32,
    /// Maximum execution time in seconds.
    #[serde(default = "default_timeout")]
    pub timeout_seconds: i32,
    /// Daily budget limit in cents.
    #[serde(default = "default_budget")]
    pub daily_budget_cents: i32,
    /// Cooldown between runs in minutes.
    #[serde(default = "default_cooldown")]
    pub cooldown_minutes: i32,
    /// Git branch prefix for agent-created branches.
    #[serde(default = "default_branch_prefix")]
    pub branch_prefix: String,
    /// What the agent produces: `pull_request`, `commit`, `analysis`, `log_only`.
    #[serde(default = "default_deliverable")]
    pub deliverable: String,
    /// Whether this agent is active.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Sandbox override. None = use global setting, Some(true) = force on, Some(false) = force off.
    #[serde(default)]
    pub sandbox: Option<bool>,
    /// Inline tool definitions available to the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AgentToolConfig>>,
    /// MCP server slugs referencing project-level definitions in Temps.
    /// Each slug is resolved to its full config at runtime and injected into the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    /// Skill slugs referencing project-level definitions in Temps.
    /// Each slug is resolved to its full content at runtime and written to `.claude/skills/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    /// Private config repo containing `.claude/` directory (skills, MCP servers, settings).
    /// Format: "owner/repo" (e.g. "myorg/claude-config"). Cloned at runtime and
    /// overlaid into the sandbox's `/home/temps/.claude/` directory (kept out
    /// of the bind-mounted `/workspace` repo to avoid leaking resolved secrets
    /// into PR diffs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_repo: Option<String>,
    /// Branch of the config repo to use (default: "main").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_repo_branch: Option<String>,
}

/// Inline tool configuration for agents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentToolConfig {
    /// Tool type identifier (e.g. "web_search", "file_search", "bash", "mcp").
    #[serde(rename = "type")]
    pub tool_type: String,
    /// Optional tool-specific configuration.
    #[serde(flatten)]
    pub config: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentTriggers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorTrigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<DeployTrigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitoring: Option<MonitoringTrigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ScheduleTrigger>,
    #[serde(default = "default_true")]
    pub manual: bool,
    /// Enable public webhook trigger. When true, Temps auto-generates a unique
    /// webhook token and exposes `POST /api/agents/webhook/{token}`.
    #[serde(default)]
    pub webhook: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorTrigger {
    #[serde(default)]
    pub new_issue: bool,
    #[serde(default)]
    pub regression: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleTrigger {
    pub cron: Option<String>,
}

fn default_max_turns() -> i32 {
    25
}
fn default_timeout() -> i32 {
    600
}
fn default_budget() -> i32 {
    500
}
fn default_cooldown() -> i32 {
    30
}
fn default_branch_prefix() -> String {
    "agents/".to_string()
}
fn default_deliverable() -> String {
    "pull_request".to_string()
}
fn default_true() -> bool {
    true
}

impl AgentYamlConfig {
    /// Resolved provider: `ai_provider` > legacy `model` > legacy `provider`.
    /// Returns `None` when no provider is specified in the YAML, meaning
    /// "use the platform default" from agent_sandbox settings.
    pub fn resolved_provider(&self) -> Option<&str> {
        self.ai_provider
            .as_deref()
            .or(self.model.as_deref())
            .or(self.provider.as_deref())
    }

    /// Resolved model id for the CLI (None means "let the CLI pick").
    /// Only the dedicated `ai_model` field counts — we never interpret the
    /// legacy `model` field as a CLI model id, since that field is already
    /// overloaded as a provider alias.
    pub fn resolved_model(&self) -> Option<&str> {
        self.ai_model.as_deref()
    }

    /// Resolved system prompt: `system` takes precedence over `prompt`.
    pub fn resolved_prompt(&self) -> Option<&str> {
        self.system.as_deref().or(self.prompt.as_deref())
    }

    /// Convert inline tools to a JSON value for DB storage.
    pub fn tools_config_json(&self) -> Option<serde_json::Value> {
        self.tools.as_ref().map(|tools| {
            serde_json::Value::Array(
                tools
                    .iter()
                    .map(|t| {
                        let mut obj = serde_json::Map::new();
                        obj.insert(
                            "type".to_string(),
                            serde_json::Value::String(t.tool_type.clone()),
                        );
                        if let serde_json::Value::Object(extra) = &t.config {
                            for (k, v) in extra {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                        serde_json::Value::Object(obj)
                    })
                    .collect(),
            )
        })
    }

    /// Convert MCP server slugs to a JSON array for DB storage.
    /// Output: `["github", "sentry"]`
    pub fn mcp_servers_json(&self) -> Option<serde_json::Value> {
        self.mcp_servers.as_ref().map(|slugs| {
            serde_json::Value::Array(
                slugs
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            )
        })
    }

    /// Convert skill slugs to a JSON array for DB storage.
    /// Output: `["blog-writer", "seo-optimizer"]`
    pub fn skills_config_json(&self) -> Option<serde_json::Value> {
        self.skills.as_ref().map(|slugs| {
            serde_json::Value::Array(
                slugs
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            )
        })
    }

    /// Convert the `on:` triggers to a JSON value for DB storage
    pub fn trigger_config_json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": self.on.error.as_ref().map(|e| serde_json::json!({
                "new_issue": e.new_issue,
                "regression": e.regression,
            })),
            "deploy": self.on.deploy.as_ref().map(|d| serde_json::json!({
                "production": d.production,
                "preview": d.preview,
            })),
            "monitoring": self.on.monitoring.as_ref().map(|m| serde_json::json!({
                "downtime": m.downtime,
                "latency_spike": m.latency_spike,
            })),
            "schedule": self.on.schedule.as_ref().map(|s| serde_json::json!({
                "cron": s.cron,
            })),
            "manual": self.on.manual,
            "webhook": self.on.webhook,
        })
    }

    /// Derive a slug from the agent name (lowercase, hyphens)
    pub fn slug(&self) -> String {
        self.name
            .to_lowercase()
            .replace(' ', "-")
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .collect()
    }
}

// ── Workflow YAML config ──────────────────────────────────────────────────────

/// Workflow YAML configuration from .temps/workflows/*.yaml
///
/// All workflows are AI-powered. The `prompt` field IS the workflow logic.
/// The AI harness (Claude/Codex/OpenCode) is the workflow engine.
/// Template variables ({{error_type}}, {{deployment_id}}) inject event context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowYamlConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub on: WorkflowTriggers,
    /// The prompt IS the workflow. Template variables are injected by Temps
    /// based on the trigger type.
    pub prompt: String,
    /// AI provider override. `None` means "use the platform default".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Preferred model for the CLI (e.g. "sonnet", "gpt-6.2-sol"). `None` = CLI default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_model: Option<String>,
    #[serde(default = "default_max_turns")]
    pub max_turns: i32,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: i32,
    #[serde(default = "default_budget")]
    pub daily_budget_cents: i32,
    #[serde(default = "default_cooldown")]
    pub cooldown_minutes: i32,
    /// "pull_request", "report", or "none"
    #[serde(default = "default_deliverable")]
    pub deliverable: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// CPU cores allocated to the sandbox (e.g. 1.0, 2.5). `None` falls back
    /// to the platform default (`AgentSandboxSettings.cpu_limit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit: Option<f64>,
    /// Memory limit in MB. `None` falls back to the platform default
    /// (`AgentSandboxSettings.memory_limit_mb`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_mb: Option<u64>,
    /// Sandbox override. None = use platform default, Some(true) = force on.
    /// Some(false) is rejected at sync time — sandbox execution is mandatory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    /// Inline tool definitions available to the workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AgentToolConfig>>,
    /// MCP server slugs referencing project- or platform-level definitions.
    /// Each slug is resolved at runtime and injected into the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    /// Skill slugs referencing project- or platform-level definitions.
    /// Each slug is resolved at runtime and written to `.claude/skills/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    /// Private config repo containing a `.claude/` directory (skills, MCP
    /// servers, settings). Format: "owner/repo". Cloned at runtime and
    /// overlaid into the sandbox's `/home/temps/.claude/` directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_repo: Option<String>,
    /// Branch of the config repo to use (default: "main").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_repo_branch: Option<String>,
}

/// All possible workflow triggers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowTriggers {
    /// Trigger on error events
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorTrigger>,
    /// Trigger on deployments
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<DeployTrigger>,
    /// Trigger on monitoring events
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitoring: Option<MonitoringTrigger>,
    /// Trigger on a cron schedule
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ScheduleTrigger>,
    /// Allow manual triggering
    #[serde(default = "default_true")]
    pub manual: bool,
}

impl Default for WorkflowTriggers {
    fn default() -> Self {
        Self {
            error: None,
            deploy: None,
            monitoring: None,
            schedule: None,
            manual: true,
        }
    }
}

/// Trigger when a deployment completes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployTrigger {
    /// Trigger on production deployments
    #[serde(default)]
    pub production: bool,
    /// Trigger on preview deployments
    #[serde(default)]
    pub preview: bool,
}

/// Trigger on monitoring events (uptime, latency).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitoringTrigger {
    /// Trigger when a monitor goes down
    #[serde(default)]
    pub downtime: bool,
    /// Trigger on latency spikes
    #[serde(default)]
    pub latency_spike: bool,
}

impl WorkflowYamlConfig {
    /// Derive a slug from the workflow name (lowercase, hyphens).
    pub fn slug(&self) -> String {
        self.name
            .to_lowercase()
            .replace(' ', "-")
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .collect()
    }

    /// Convert the `on:` triggers to a JSON value for DB storage.
    pub fn trigger_config_json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": self.on.error.as_ref().map(|e| serde_json::json!({
                "new_issue": e.new_issue,
                "regression": e.regression,
            })),
            "deploy": self.on.deploy.as_ref().map(|d| serde_json::json!({
                "production": d.production,
                "preview": d.preview,
            })),
            "monitoring": self.on.monitoring.as_ref().map(|m| serde_json::json!({
                "downtime": m.downtime,
                "latency_spike": m.latency_spike,
            })),
            "schedule": self.on.schedule.as_ref().map(|s| serde_json::json!({
                "cron": s.cron,
            })),
            "manual": self.on.manual,
        })
    }
}

// ── Metric alert YAML config ──────────────────────────────────────────────────

/// A metric alert rule declared in `.temps.yaml`.
///
/// Exactly one of `condition` or `detection` must be set:
/// - `condition` declares a `static` threshold rule (the common case).
/// - `detection` declares an advanced detector. Only `kind: anomaly` is
///   accepted — it's the only non-static detector `temps-otel`'s evaluator
///   actually runs. `forecast`/`outlier`/`auto_watch` are typed in the
///   database schema for forward-compat but have no evaluator implementation
///   yet, so a rule using them would be silently dead (created, never fired);
///   declaring one here is therefore a parse error, not a no-op.
///
/// ## Examples
/// ```yaml
/// alerts:
///   - name: High error rate
///     metric: http.server.errors
///     aggregation: rate
///     condition: "> 0.05"
///     window: 5m
///     for: 2m
///     severity: warning
///
///   - name: CPU usage anomaly
///     metric: system.cpu.utilization
///     aggregation: avg
///     window: 5m
///     severity: warning
///     detection:
///       kind: anomaly
///       algorithm: robust      # robust | basic (agile/ewma have no evaluator yet)
///       deviations: 3.0
///       direction: both        # both | above | below
///       seasonality: daily     # none | hourly | daily | weekly
///       pct_anomalous: 1.0
///       baseline_lookback_days: 14
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricAlertYamlConfig {
    /// Human-readable name for the rule. Used as the upsert key within
    /// `(project_id, environment_id)` — rules are matched by name when
    /// reconciling; rename = delete-old + create-new.
    pub name: String,

    /// Metric name to evaluate (e.g. `http.server.duration`,
    /// `http.server.errors`, `system.cpu.utilization`).
    pub metric: String,

    /// Aggregation function applied to the metric over the window.
    /// One of: `avg`, `sum`, `min`, `max`, `count`, `rate`,
    /// `p50`, `p90`, `p95`, `p99`.
    #[serde(default = "default_alert_aggregation")]
    pub aggregation: String,

    /// Threshold condition in the form `"<op> <value>"`, e.g. `"> 0.05"`,
    /// `"< 100"`, `">= 500"`, `"<= 0"`, `"== 42"`. Only `>`, `<`, `>=`,
    /// `<=`, and `==` are recognised. Parsed into a `static` detection config
    /// (comparator + threshold). Mutually exclusive with `detection`; exactly
    /// one of the two must be set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,

    /// Advanced detector, alternative to `condition`. See the type docs for
    /// which kinds are actually evaluable. Mutually exclusive with
    /// `condition`; exactly one of the two must be set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detection: Option<AlertDetectionYamlConfig>,

    /// Evaluation window expressed as a duration string, e.g. `5m`, `30s`,
    /// `1h`. Parsed to `window_secs`. Required field; no default.
    pub window: String,

    /// How long the breach must persist before the rule fires, e.g. `2m`,
    /// `30s`. Parsed to `for_duration_secs`. Defaults to `"0s"` (fire
    /// immediately on first breaching evaluation).
    #[serde(rename = "for", default = "default_alert_for_duration")]
    pub for_duration: String,

    /// Severity used when the rule fires. One of: `info`, `warning`,
    /// `critical`. Defaults to `warning`.
    #[serde(default = "default_alert_severity")]
    pub severity: String,

    /// Whether the rule is active. Defaults to `true`.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// AND-combined label equality filters. Each entry is a two-element list
    /// `[key, value]`, e.g. `[[method, GET], [status, "500"]]`. Defaults to
    /// empty (no filtering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_filters: Option<Vec<[String; 2]>>,

    /// Label keys to group by for per-series evaluation, e.g.
    /// `[endpoint, region]`. Defaults to empty (single aggregate stream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<Vec<String>>,
}

/// Advanced detector declared under `alerts[].detection`.
///
/// Only `kind: anomaly` is accepted by [`MetricAlertYamlConfig::parsed_detection`]
/// today. `forecast`/`outlier`/`auto_watch` are typed on the `metric_alert_rules`
/// schema (via `temps_otel::detectors::DetectionConfig`) but have no evaluator
/// implementation, so they are rejected here with an explicit error rather than
/// silently accepted as a dead rule. Fields beyond `kind` only apply to `anomaly`
/// and are ignored (with defaults) otherwise — validated at parse time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertDetectionYamlConfig {
    /// Detector kind. Only `"anomaly"` is currently evaluable.
    pub kind: String,

    /// Baseline algorithm: `robust` (default) or `basic`. `agile`/`ewma` are
    /// typed but not yet evaluated and are rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<String>,

    /// Band width in robust standard deviations. Defaults to `3.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deviations: Option<f64>,

    /// Which side(s) of the band count as a deviation: `both` (default),
    /// `above`, or `below`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,

    /// Seasonality model for the baseline: `none` (default), `hourly`,
    /// `daily`, or `weekly`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seasonality: Option<String>,

    /// Fraction (0, 1] of points in the window that must be anomalous to
    /// fire. Defaults to `1.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pct_anomalous: Option<f64>,

    /// How far back (days, 1–90) to build the baseline. `None` = evaluator
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_lookback_days: Option<i32>,
}

fn default_alert_aggregation() -> String {
    "avg".to_string()
}

fn default_alert_for_duration() -> String {
    "0s".to_string()
}

fn default_alert_severity() -> String {
    "warning".to_string()
}

/// Parse a human-readable duration string to seconds.
///
/// Supports: `Ns` (seconds), `Nm` (minutes), `Nh` (hours).
/// Returns an error string when the format is unrecognised.
pub fn parse_duration_secs(s: &str) -> Result<i32, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration string".to_string());
    }
    let (num_str, unit) = if let Some(n) = s.strip_suffix('s') {
        (n, 1i32)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60i32)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600i32)
    } else {
        return Err(format!(
            "unrecognised duration unit in '{}'; expected 's', 'm', or 'h'",
            s
        ));
    };
    let n: i32 = num_str.trim().parse().map_err(|_| {
        format!(
            "invalid duration '{}': '{}' is not a valid integer",
            s, num_str
        )
    })?;
    if n < 0 {
        return Err(format!("duration '{}' must not be negative", s));
    }
    Ok(n * unit)
}

/// Parse a condition string like `"> 0.05"` into `(comparator, threshold)`.
///
/// Recognised comparators: `>`, `<`, `>=`, `<=`, `==`.
/// Returns an error string when the format is unrecognised.
pub fn parse_condition(condition: &str) -> Result<(String, f64), String> {
    let condition = condition.trim();
    // Try two-char operators first so `>=` isn't misparsed as `>`.
    let (comparator, rest) = if let Some(r) = condition.strip_prefix(">=") {
        (">=", r)
    } else if let Some(r) = condition.strip_prefix("<=") {
        ("<=", r)
    } else if let Some(r) = condition.strip_prefix("==") {
        ("==", r)
    } else if let Some(r) = condition.strip_prefix('>') {
        (">", r)
    } else if let Some(r) = condition.strip_prefix('<') {
        ("<", r)
    } else {
        return Err(format!(
            "unrecognised comparator in condition '{}'; expected one of >, <, >=, <=, ==",
            condition
        ));
    };
    let threshold: f64 = rest.trim().parse().map_err(|_| {
        format!(
            "invalid threshold in condition '{}': '{}' is not a valid number",
            condition,
            rest.trim()
        )
    })?;
    Ok((comparator.to_string(), threshold))
}

impl MetricAlertYamlConfig {
    /// Parse `window` to seconds.
    pub fn window_secs(&self) -> Result<i32, String> {
        parse_duration_secs(&self.window)
    }

    /// Parse `for` to seconds.
    pub fn for_duration_secs(&self) -> Result<i32, String> {
        parse_duration_secs(&self.for_duration)
    }

    /// Parse `condition` into `(comparator, threshold)`. Only meaningful when
    /// `detection` is unset — callers should check [`Self::detection_source`]
    /// first.
    pub fn parsed_condition(&self) -> Result<(String, f64), String> {
        match &self.condition {
            Some(c) => parse_condition(c),
            None => Err("no `condition` set on this alert".to_string()),
        }
    }

    /// Validate that exactly one of `condition`/`detection` is set, and that
    /// `detection.kind` (if set) is a currently-evaluable kind. Returns a
    /// human-readable error naming the rule otherwise.
    pub fn detection_source(&self) -> Result<(), String> {
        match (&self.condition, &self.detection) {
            (Some(_), Some(_)) => Err(format!(
                "alert '{}' sets both `condition` and `detection`; exactly one is allowed",
                self.name
            )),
            (None, None) => Err(format!(
                "alert '{}' sets neither `condition` nor `detection`; exactly one is required",
                self.name
            )),
            (Some(_), None) => Ok(()),
            (None, Some(d)) => {
                if d.kind == "anomaly" {
                    Ok(())
                } else {
                    Err(format!(
                        "alert '{}' declares detection kind '{}', which has no evaluator yet \
                         (only 'anomaly' is currently supported from .temps.yaml; \
                         forecast/outlier/auto_watch remain UI/API-only)",
                        self.name, d.kind
                    ))
                }
            }
        }
    }

    /// Label filters as `Vec<(String, String)>`.
    pub fn label_filters_pairs(&self) -> Vec<(String, String)> {
        self.label_filters
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|[k, v]| (k.clone(), v.clone()))
            .collect()
    }

    /// Group-by keys as `Vec<String>`.
    pub fn group_by_keys(&self) -> Vec<String> {
        self.group_by.clone().unwrap_or_default()
    }
}

impl TempsConfig {
    /// Parse configuration from YAML string
    pub fn from_yaml(yaml: &str) -> Result<Self, yaml_serde::Error> {
        yaml_serde::from_str(yaml)
    }

    /// Serialize configuration to YAML string
    pub fn to_yaml(&self) -> Result<String, yaml_serde::Error> {
        yaml_serde::to_string(self)
    }

    /// Check if configuration has any cron jobs defined
    pub fn has_crons(&self) -> bool {
        self.cron.as_ref().is_some_and(|c| !c.is_empty())
    }

    /// Get cron jobs, or empty vec if none defined
    pub fn cron_jobs(&self) -> Vec<&CronJobConfig> {
        self.cron.as_ref().map_or(vec![], |c| c.iter().collect())
    }

    /// Check if configuration has custom build settings
    pub fn has_build_config(&self) -> bool {
        self.build.is_some()
    }

    /// Check if the configuration declares any metric alert rules.
    pub fn has_alerts(&self) -> bool {
        self.alerts.as_ref().is_some_and(|a| !a.is_empty())
    }

    /// Return the declared metric alert configs (empty slice if none).
    pub fn alert_configs(&self) -> Vec<&MetricAlertYamlConfig> {
        self.alerts.as_ref().map_or(vec![], |a| a.iter().collect())
    }
}

/// A top-level key in `.temps.yaml` that no setting reads, so whatever it
/// holds is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownConfigKey {
    pub key: String,
    /// The known key it most likely meant (`crons` → `cron`).
    pub suggestion: Option<&'static str>,
}

impl std::fmt::Display for UnknownConfigKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.suggestion {
            Some(suggestion) => write!(
                f,
                "unknown top-level key `{}` was ignored (did you mean `{suggestion}`?)",
                self.key
            ),
            None => write!(f, "unknown top-level key `{}` was ignored", self.key),
        }
    }
}

/// Most unknown keys reported for one file: a pasted document of another
/// format should not flood the deployment log.
pub const MAX_UNKNOWN_CONFIG_KEYS: usize = 20;

/// Keys longer than this are reported without a suggestion: no known key is
/// close to them, and edit distance is quadratic in the length.
const MAX_SUGGESTED_KEY_LEN: usize = 64;

impl TempsConfig {
    /// The top-level keys `.temps.yaml` accepts, as serde reads them.
    pub fn known_top_level_keys() -> &'static [&'static str] {
        let mut fields: &'static [&'static str] = &[];
        // Deserialising from `FieldNames` fails by design once the struct
        // has named its fields; only the names are wanted.
        let _ = TempsConfig::deserialize(FieldNames(&mut fields));
        fields
    }

    /// Top-level keys of `yaml` that no setting reads, in file order, at
    /// most [`MAX_UNKNOWN_CONFIG_KEYS`]. A document that is not a mapping
    /// has none (parsing it reports the problem).
    pub fn unknown_top_level_keys(yaml: &str) -> Vec<UnknownConfigKey> {
        let Ok(yaml_serde::Value::Mapping(mapping)) = yaml_serde::from_str(yaml) else {
            return Vec::new();
        };
        let known = Self::known_top_level_keys();
        mapping
            .keys()
            .filter_map(|key| match key {
                yaml_serde::Value::String(key) => Some(key.as_str()),
                _ => None,
            })
            .filter(|key| !known.contains(key))
            .take(MAX_UNKNOWN_CONFIG_KEYS)
            .map(|key| UnknownConfigKey {
                key: key.to_string(),
                suggestion: closest_key(key, known),
            })
            .collect()
    }
}

/// The known key `key` was most likely meant to be: the same once case,
/// `_` and `-` are ignored (`deployment_workflows`), or within a small edit
/// distance (`crons`, `helth`).
fn closest_key(key: &str, known: &[&'static str]) -> Option<&'static str> {
    if key.len() > MAX_SUGGESTED_KEY_LEN {
        return None;
    }
    let normalise = |name: &str| -> Vec<char> {
        name.chars()
            .filter(|c| *c != '_' && *c != '-')
            .flat_map(char::to_lowercase)
            .collect()
    };
    let wanted = normalise(key);
    let allowed = if wanted.len() <= 4 { 1 } else { 2 };
    known
        .iter()
        .map(|candidate| (edit_distance(&wanted, &normalise(candidate)), *candidate))
        .filter(|(distance, _)| *distance <= allowed)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// Levenshtein distance between two short names.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(ca != cb);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

/// A deserializer that only records the field names a struct asks for.
struct FieldNames<'a>(&'a mut &'static [&'static str]);

impl<'de> serde::Deserializer<'de> for FieldNames<'_> {
    type Error = serde::de::value::Error;

    fn deserialize_any<V: serde::de::Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom("only struct field names are read"))
    }

    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        *self.0 = fields;
        Err(serde::de::Error::custom("only struct field names are read"))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
        byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map
        enum identifier ignored_any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_top_level_key_is_known_by_its_yaml_name() {
        let known = TempsConfig::known_top_level_keys();
        for key in [
            "deploymentWorkflows",
            "cron",
            "build",
            "env",
            "health",
            "agents",
            "workflows",
            "sourceContext",
            "alerts",
        ] {
            assert!(known.contains(&key), "{key} missing from {known:?}");
        }
    }

    /// The reported failure: `crons:` instead of `cron:` deployed without a
    /// word, and no cron ever ran.
    #[test]
    fn a_misspelt_top_level_key_is_reported_with_the_key_it_meant() {
        let yaml = "crons:\n  - path: /api/cron/report\n    schedule: \"*/5 * * * *\"\n\
                    deployment_workflows: [nightly]\nhelth: {}\ncron: []\nsomething_else: 1\n";
        let unknown = TempsConfig::unknown_top_level_keys(yaml);
        assert_eq!(
            unknown,
            vec![
                UnknownConfigKey {
                    key: "crons".into(),
                    suggestion: Some("cron"),
                },
                UnknownConfigKey {
                    key: "deployment_workflows".into(),
                    suggestion: Some("deploymentWorkflows"),
                },
                UnknownConfigKey {
                    key: "helth".into(),
                    suggestion: Some("health"),
                },
                UnknownConfigKey {
                    key: "something_else".into(),
                    suggestion: None,
                },
            ]
        );
        assert_eq!(
            unknown[0].to_string(),
            "unknown top-level key `crons` was ignored (did you mean `cron`?)"
        );
        // The file still parses: an unknown key never fails a deploy.
        assert!(TempsConfig::from_yaml(yaml).is_ok());
    }

    #[test]
    fn a_valid_or_non_mapping_document_has_no_unknown_keys() {
        assert!(TempsConfig::unknown_top_level_keys("cron: []\nbuild: {}\n").is_empty());
        assert!(TempsConfig::unknown_top_level_keys("").is_empty());
        assert!(TempsConfig::unknown_top_level_keys("- a\n- b\n").is_empty());
        let many: String = (0..100).map(|i| format!("key{i}: 1\n")).collect();
        assert_eq!(
            TempsConfig::unknown_top_level_keys(&many).len(),
            MAX_UNKNOWN_CONFIG_KEYS
        );
    }

    #[test]
    fn test_parse_secret_build_args_opt_in() {
        let config = TempsConfig::from_yaml(
            "build:\n  secret_build_args:\n    - API_KEY\n    - SIGNING_KEY\n",
        )
        .unwrap();
        assert_eq!(
            config.build.unwrap().secret_build_args,
            Some(vec!["API_KEY".to_string(), "SIGNING_KEY".to_string()])
        );
        let config = TempsConfig::from_yaml("build:\n  dockerfile: Dockerfile\n").unwrap();
        assert_eq!(config.build.unwrap().secret_build_args, None);
    }

    #[test]
    fn test_parse_complete_config() {
        let yaml = r#"
cron:
  - path: /api/cron/cleanup
    schedule: "0 0 * * *"
    name: "Daily Cleanup"
  - path: /api/cron/reports
    schedule: "0 9 * * 1"
    name: "Weekly Reports"

build:
  dockerfile: docker/Dockerfile
  context: .
  args:
    NODE_ENV: production
    API_URL: https://api.example.com

env:
  DATABASE_URL: postgres://localhost/db
  REDIS_URL: redis://localhost:6379

health:
  path: /health
  status: 200
  interval: 30
  timeout: 5
  retries: 3
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();

        // Verify cron jobs
        assert!(config.has_crons());
        let crons = config.cron.as_ref().unwrap();
        assert_eq!(crons.len(), 2);
        assert_eq!(crons[0].path, "/api/cron/cleanup");
        assert_eq!(crons[0].schedule, "0 0 * * *");
        assert_eq!(crons[0].name.as_deref(), Some("Daily Cleanup"));
        assert_eq!(crons[1].path, "/api/cron/reports");
        assert_eq!(crons[1].schedule, "0 9 * * 1");

        // Verify build config
        assert!(config.has_build_config());
        let build = config.build.as_ref().unwrap();
        assert_eq!(build.dockerfile.as_deref(), Some("docker/Dockerfile"));
        assert_eq!(build.context.as_deref(), Some("."));
        assert_eq!(
            build.args.as_ref().unwrap().get("NODE_ENV"),
            Some(&"production".to_string())
        );

        // Verify env vars
        let env = config.env.as_ref().unwrap();
        assert_eq!(
            env.get("DATABASE_URL"),
            Some(&"postgres://localhost/db".to_string())
        );

        // Verify health check
        let health = config.health.as_ref().unwrap();
        assert_eq!(health.path, "/health");
        assert_eq!(health.status, 200);
        assert_eq!(health.interval, 30);
        assert_eq!(health.timeout, 5);
        assert_eq!(health.retries, 3);
    }

    #[test]
    fn test_parse_minimal_config() {
        let yaml = r#"
cron:
  - path: /api/cron/task
    schedule: "*/5 * * * *"
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(config.has_crons());
        assert!(!config.has_build_config());
        assert!(config.env.is_none());
        assert!(config.health.is_none());

        let crons = config.cron_jobs();
        assert_eq!(crons.len(), 1);
        assert_eq!(crons[0].path, "/api/cron/task");
    }

    #[test]
    fn test_parse_empty_config() {
        let yaml = "";
        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(!config.has_crons());
        assert!(!config.has_build_config());
        assert_eq!(config.cron_jobs().len(), 0);
    }

    #[test]
    fn job_cron_entries_parse_next_to_http_ones() {
        let yaml = r#"
cron:
  - path: /api/cron/cleanup
    schedule: "0 * * * *"
  - name: nightly-report
    command: ["bin/report", "--yesterday"]
    schedule: "0 3 * * *"
    concurrency_policy: replace
    starting_deadline_seconds: 120
    retry_limit: 2
    timeout_seconds: 1800
    ttl_seconds_after_finished: 60
"#;
        let config = TempsConfig::from_yaml(yaml).unwrap();
        let crons = config.cron_jobs();
        assert_eq!(crons.len(), 2);

        assert!(!crons[0].is_job());
        assert!(crons[0].job_only_fields().is_empty());

        let job = crons[1];
        assert!(job.is_job());
        assert!(job.path.is_empty());
        assert_eq!(
            job.command.as_deref(),
            Some(&["bin/report".to_string(), "--yesterday".to_string()][..])
        );
        assert_eq!(job.concurrency_policy, Some(CronConcurrencyPolicy::Replace));
        assert_eq!(job.starting_deadline_seconds, Some(120));
        assert_eq!(job.retry_limit, Some(2));
        assert_eq!(job.timeout_seconds, Some(1800));
        assert_eq!(job.ttl_seconds_after_finished, Some(60));
        assert_eq!(job.job_only_fields().len(), 5);
    }

    #[test]
    fn an_unknown_concurrency_policy_is_a_parse_error_and_stored_values_default_to_forbid() {
        let yaml = r#"
cron:
  - command: ["true"]
    schedule: "* * * * *"
    concurrency_policy: sometimes
"#;
        assert!(TempsConfig::from_yaml(yaml).is_err());
        assert_eq!(
            CronConcurrencyPolicy::default(),
            CronConcurrencyPolicy::Forbid
        );
        assert_eq!(
            CronConcurrencyPolicy::from_stored("allow"),
            CronConcurrencyPolicy::Allow
        );
        assert_eq!(
            CronConcurrencyPolicy::from_stored("garbage"),
            CronConcurrencyPolicy::Forbid
        );
        for policy in [
            CronConcurrencyPolicy::Allow,
            CronConcurrencyPolicy::Forbid,
            CronConcurrencyPolicy::Replace,
        ] {
            assert_eq!(CronConcurrencyPolicy::from_stored(policy.as_str()), policy);
        }
    }

    #[test]
    fn test_parse_config_no_crons() {
        let yaml = r#"
build:
  dockerfile: Dockerfile
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(!config.has_crons());
        assert!(config.has_build_config());
    }

    #[test]
    fn test_serialize_config() {
        let config = TempsConfig {
            cron: Some(vec![CronJobConfig {
                path: "/api/cron/test".to_string(),
                schedule: "0 0 * * *".to_string(),
                name: Some("Test Cron".to_string()),
                ..Default::default()
            }]),
            build: None,
            env: None,
            health: None,
            agents: None,
            workflows: None,
            deployment_workflows: vec![],
            source_context: None,
            alerts: None,
        };

        let yaml = config.to_yaml().unwrap();
        assert!(yaml.contains("path: /api/cron/test"));
        assert!(yaml.contains("schedule: 0 0 * * *"));
    }

    #[test]
    fn test_health_check_defaults() {
        let yaml = r#"
health:
  path: /health
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        let health = config.health.as_ref().unwrap();
        assert_eq!(health.path, "/health");
        assert_eq!(health.status, 200); // default
        assert_eq!(health.interval, 30); // default
        assert_eq!(health.timeout, 5); // default
        assert_eq!(health.retries, 3); // default
    }

    #[test]
    fn test_agent_yaml_parsing() {
        let yaml = r#"
name: error-fixer
description: Fixes production errors
on:
  error:
    new_issue: true
    regression: true
  manual: true
prompt: |
  Fix the error: {{error_type}}
provider: claude_cli
max_turns: 25
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.name, "error-fixer");
        assert_eq!(agent.slug(), "error-fixer");
        assert!(agent.on.error.as_ref().unwrap().new_issue);
        assert!(agent.prompt.unwrap().contains("{{error_type}}"));
    }

    #[test]
    fn test_agent_yaml_defaults() {
        let yaml = "name: minimal-agent\n";
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.provider, None);
        assert_eq!(agent.max_turns, 25);
        assert_eq!(agent.timeout_seconds, 600);
        assert!(agent.enabled);
    }

    #[test]
    fn test_agent_slug_normalizes_spaces_and_special_chars() {
        let yaml = "name: My Cool Agent!\n";
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.slug(), "my-cool-agent");
    }

    #[test]
    fn test_workflow_yaml_parsing() {
        let yaml = r#"
name: Error Autofix
description: Investigates and fixes new production errors
on:
  error:
    new_issue: true
    regression: true
  manual: true
prompt: |
  A production error was detected:
  Type: {{error_type}}
  Message: {{error_message}}
provider: claude_cli
max_turns: 25
deliverable: pull_request
"#;
        let workflow: WorkflowYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(workflow.name, "Error Autofix");
        assert_eq!(workflow.slug(), "error-autofix");
        assert!(workflow.on.error.as_ref().unwrap().new_issue);
        assert!(workflow.prompt.contains("{{error_type}}"));
        assert_eq!(workflow.deliverable, "pull_request");
    }

    #[test]
    fn test_workflow_deploy_trigger() {
        let yaml = r#"
name: Deploy Guardian
on:
  deploy:
    production: true
    preview: false
prompt: Watch this deploy for regressions
deliverable: report
"#;
        let workflow: WorkflowYamlConfig = yaml_serde::from_str(yaml).unwrap();
        let deploy = workflow.on.deploy.as_ref().unwrap();
        assert!(deploy.production);
        assert!(!deploy.preview);
        assert_eq!(workflow.deliverable, "report");
    }

    #[test]
    fn test_workflow_monitoring_trigger() {
        let yaml = r#"
name: Downtime Investigator
on:
  monitoring:
    downtime: true
    latency_spike: false
prompt: Investigate the downtime
deliverable: report
"#;
        let workflow: WorkflowYamlConfig = yaml_serde::from_str(yaml).unwrap();
        let monitoring = workflow.on.monitoring.as_ref().unwrap();
        assert!(monitoring.downtime);
        assert!(!monitoring.latency_spike);
    }

    #[test]
    fn test_workflow_trigger_config_json() {
        let yaml = r#"
name: test-workflow
on:
  error:
    new_issue: true
    regression: false
  deploy:
    production: true
  schedule:
    cron: "0 */6 * * *"
  manual: false
prompt: Do something
"#;
        let workflow: WorkflowYamlConfig = yaml_serde::from_str(yaml).unwrap();
        let json = workflow.trigger_config_json();
        assert_eq!(json["manual"], false);
        assert_eq!(json["error"]["new_issue"], true);
        assert_eq!(json["deploy"]["production"], true);
        assert_eq!(json["schedule"]["cron"], "0 */6 * * *");
    }

    #[test]
    fn test_workflow_defaults() {
        let yaml = r#"
name: minimal
prompt: do something
"#;
        let workflow: WorkflowYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(workflow.provider, None);
        assert_eq!(workflow.max_turns, 25);
        assert_eq!(workflow.timeout_seconds, 600);
        assert!(workflow.enabled);
        assert!(workflow.on.manual);
    }

    #[test]
    fn test_agent_trigger_config_json() {
        let yaml = r#"
name: test-agent
on:
  error:
    new_issue: true
    regression: false
  schedule:
    cron: "0 9 * * 1"
  manual: false
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        let json = agent.trigger_config_json();
        assert_eq!(json["manual"], false);
        assert_eq!(json["error"]["new_issue"], true);
        assert_eq!(json["error"]["regression"], false);
        assert_eq!(json["schedule"]["cron"], "0 9 * * 1");
    }

    #[test]
    fn test_agent_yaml_with_config_repo() {
        let yaml = r#"
name: error-fixer
on:
  error:
    new_issue: true
config_repo: myorg/claude-config
config_repo_branch: develop
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.config_repo.as_deref(), Some("myorg/claude-config"));
        assert_eq!(agent.config_repo_branch.as_deref(), Some("develop"));
    }

    #[test]
    fn test_agent_yaml_without_config_repo_defaults_to_none() {
        let yaml = "name: minimal-agent\n";
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert!(agent.config_repo.is_none());
        assert!(agent.config_repo_branch.is_none());
    }

    #[test]
    fn test_agent_yaml_model_alias_takes_precedence_over_provider() {
        let yaml = r#"
name: test-agent
model: opencode
provider: claude_cli
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.resolved_provider(), Some("opencode"));
    }

    #[test]
    fn test_agent_yaml_system_alias_takes_precedence_over_prompt() {
        let yaml = r#"
name: test-agent
system: You are a system prompt
prompt: You are a prompt
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.resolved_prompt(), Some("You are a system prompt"));
    }

    #[test]
    fn test_agent_yaml_prompt_used_when_no_system() {
        let yaml = r#"
name: test-agent
prompt: You are a prompt
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.resolved_prompt(), Some("You are a prompt"));
    }

    #[test]
    fn test_agent_yaml_no_provider_returns_none() {
        let yaml = "name: test-agent\n";
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.resolved_provider(), None);
    }

    #[test]
    fn test_agent_yaml_with_tools() {
        let yaml = r#"
name: test-agent
model: claude_cli
system: Fix errors
tools:
  - type: web_search
  - type: mcp
    server: my-server
    url: http://localhost:8080
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        let tools = agent.tools.as_ref().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].tool_type, "web_search");
        assert_eq!(tools[1].tool_type, "mcp");

        let json = agent.tools_config_json().unwrap();
        let arr = json.as_array().unwrap();
        assert_eq!(arr[0]["type"], "web_search");
        assert_eq!(arr[1]["type"], "mcp");
        assert_eq!(arr[1]["server"], "my-server");
    }

    #[test]
    fn test_agent_yaml_claude_managed_style() {
        // Full Claude Managed Agents-style YAML
        let yaml = r#"
name: Coding Assistant
description: Fixes production errors and creates PRs
model: claude_cli
system: |
  You are a helpful coding agent. Analyze errors and create fixes.
  Always write tests for your changes.
on:
  error:
    new_issue: true
  manual: true
tools:
  - type: web_search
deliverable: pull_request
max_turns: 30
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.name, "Coding Assistant");
        assert_eq!(agent.resolved_provider(), Some("claude_cli"));
        assert!(agent
            .resolved_prompt()
            .unwrap()
            .contains("helpful coding agent"));
        assert_eq!(agent.tools.as_ref().unwrap().len(), 1);
        assert_eq!(agent.deliverable, "pull_request");
        assert_eq!(agent.max_turns, 30);
    }

    #[test]
    fn test_custom_tools_yaml_roundtrip() {
        let yaml = r#"
name: Tool Agent
on:
  manual: true
tools:
  - type: custom
    name: get_weather
    description: Get current weather for a location
    webhook_url: https://api.example.com/weather
    input_schema:
      type: object
      properties:
        city:
          type: string
          description: City name
      required:
        - city
    headers:
      Authorization: "Bearer ${TEMPS_SECRET:weather_key}"
  - type: custom
    name: query_db
    description: Run a database query
    webhook_url: https://api.example.com/query
    input_schema:
      type: object
      properties:
        query:
          type: string
      required:
        - query
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(agent.tools.as_ref().unwrap().len(), 2);

        let tools_json = agent.tools_config_json().unwrap();
        let arr = tools_json.as_array().unwrap();
        assert_eq!(arr.len(), 2);

        // First tool should have all custom fields preserved
        let t0 = &arr[0];
        assert_eq!(t0["type"], "custom");
        assert_eq!(t0["name"], "get_weather");
        assert_eq!(t0["webhook_url"], "https://api.example.com/weather");
        assert!(t0["input_schema"]["properties"]["city"].is_object());
        assert_eq!(
            t0["headers"]["Authorization"],
            "Bearer ${TEMPS_SECRET:weather_key}"
        );

        // Second tool
        let t1 = &arr[1];
        assert_eq!(t1["type"], "custom");
        assert_eq!(t1["name"], "query_db");
    }

    #[test]
    fn test_agent_yaml_with_skill_and_mcp_slugs() {
        let yaml = r#"
name: content-writer
skills: [blog-writer, seo-optimizer]
mcp_servers: [browser, github]
"#;
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(
            agent.skills.as_ref().unwrap(),
            &["blog-writer", "seo-optimizer"]
        );
        assert_eq!(agent.mcp_servers.as_ref().unwrap(), &["browser", "github"]);

        let skills_json = agent.skills_config_json().unwrap();
        assert_eq!(
            skills_json,
            serde_json::json!(["blog-writer", "seo-optimizer"])
        );

        let mcp_json = agent.mcp_servers_json().unwrap();
        assert_eq!(mcp_json, serde_json::json!(["browser", "github"]));
    }

    #[test]
    fn test_agent_yaml_no_skills_or_mcp_defaults_to_none() {
        let yaml = "name: minimal\n";
        let agent: AgentYamlConfig = yaml_serde::from_str(yaml).unwrap();
        assert!(agent.skills.is_none());
        assert!(agent.mcp_servers.is_none());
        assert!(agent.skills_config_json().is_none());
        assert!(agent.mcp_servers_json().is_none());
    }

    // ── Metric alert YAML parsing ─────────────────────────────────────────────

    #[test]
    fn test_parse_alert_config_full() {
        let yaml = r#"
alerts:
  - name: High error rate
    metric: http.server.errors
    aggregation: rate
    condition: "> 0.05"
    window: 5m
    for: 2m
    severity: warning
    enabled: true
    label_filters:
      - [method, GET]
    group_by: [endpoint]
"#;
        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(config.has_alerts());

        let alerts = config.alert_configs();
        assert_eq!(alerts.len(), 1);

        let a = &alerts[0];
        assert_eq!(a.name, "High error rate");
        assert_eq!(a.metric, "http.server.errors");
        assert_eq!(a.aggregation, "rate");
        assert_eq!(a.condition.as_deref(), Some("> 0.05"));
        assert_eq!(a.window, "5m");
        assert_eq!(a.for_duration, "2m");
        assert_eq!(a.severity, "warning");
        assert!(a.enabled);

        assert_eq!(a.window_secs().unwrap(), 300);
        assert_eq!(a.for_duration_secs().unwrap(), 120);

        let (cmp, threshold) = a.parsed_condition().unwrap();
        assert_eq!(cmp, ">");
        assert!((threshold - 0.05).abs() < f64::EPSILON);

        assert_eq!(
            a.label_filters_pairs(),
            vec![("method".to_string(), "GET".to_string())]
        );
        assert_eq!(a.group_by_keys(), vec!["endpoint".to_string()]);
    }

    #[test]
    fn test_parse_alert_config_minimal_defaults() {
        let yaml = r#"
alerts:
  - name: CPU spike
    metric: system.cpu.utilization
    condition: ">= 90"
    window: 1m
"#;
        let config = TempsConfig::from_yaml(yaml).unwrap();
        let alerts = config.alert_configs();
        assert_eq!(alerts.len(), 1);

        let a = &alerts[0];
        // Default aggregation
        assert_eq!(a.aggregation, "avg");
        // Default for_duration
        assert_eq!(a.for_duration, "0s");
        assert_eq!(a.for_duration_secs().unwrap(), 0);
        // Default severity
        assert_eq!(a.severity, "warning");
        // Default enabled
        assert!(a.enabled);
        // No filters
        assert!(a.label_filters_pairs().is_empty());
        assert!(a.group_by_keys().is_empty());

        let (cmp, threshold) = a.parsed_condition().unwrap();
        assert_eq!(cmp, ">=");
        assert!((threshold - 90.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_has_alerts_false_when_absent() {
        let yaml = "cron:\n  - path: /health\n    schedule: \"* * * * *\"\n";
        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(!config.has_alerts());
        assert!(config.alert_configs().is_empty());
    }

    #[test]
    fn test_has_alerts_false_when_empty_list() {
        let yaml = "alerts: []\n";
        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(!config.has_alerts());
    }

    #[test]
    fn test_parse_multiple_alerts() {
        let yaml = r#"
alerts:
  - name: High latency
    metric: http.server.duration
    aggregation: p95
    condition: "> 2000"
    window: 5m
    severity: critical
  - name: Low throughput
    metric: http.server.request_count
    aggregation: rate
    condition: "< 10"
    window: 10m
    severity: info
"#;
        let config = TempsConfig::from_yaml(yaml).unwrap();
        let alerts = config.alert_configs();
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0].name, "High latency");
        assert_eq!(alerts[0].aggregation, "p95");
        assert_eq!(alerts[1].name, "Low throughput");
        assert_eq!(alerts[1].severity, "info");
    }

    #[test]
    fn test_parse_duration_secs_valid() {
        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("1h").unwrap(), 3600);
        assert_eq!(parse_duration_secs("0s").unwrap(), 0);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
    }

    #[test]
    fn test_parse_duration_secs_invalid() {
        assert!(parse_duration_secs("").is_err());
        assert!(parse_duration_secs("5d").is_err()); // unsupported unit
        assert!(parse_duration_secs("abc").is_err());
        assert!(parse_duration_secs("-1m").is_err()); // negative
        assert!(parse_duration_secs("m").is_err()); // missing number
    }

    #[test]
    fn test_parse_condition_valid() {
        let (cmp, t) = parse_condition("> 0.05").unwrap();
        assert_eq!(cmp, ">");
        assert!((t - 0.05).abs() < f64::EPSILON);

        let (cmp, t) = parse_condition("< 100").unwrap();
        assert_eq!(cmp, "<");
        assert!((t - 100.0).abs() < f64::EPSILON);

        let (cmp, t) = parse_condition(">= 500").unwrap();
        assert_eq!(cmp, ">=");
        assert!((t - 500.0).abs() < f64::EPSILON);

        let (cmp, t) = parse_condition("<= 0").unwrap();
        assert_eq!(cmp, "<=");
        assert!((t - 0.0).abs() < f64::EPSILON);

        let (cmp, t) = parse_condition("== 42").unwrap();
        assert_eq!(cmp, "==");
        assert!((t - 42.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_parse_condition_invalid() {
        assert!(parse_condition("!= 5").is_err()); // unsupported operator
        assert!(parse_condition("> abc").is_err()); // non-numeric threshold
        assert!(parse_condition("").is_err());
        assert!(parse_condition("5").is_err()); // missing operator
    }

    #[test]
    fn test_alert_config_alongside_cron() {
        let yaml = r#"
cron:
  - path: /health
    schedule: "* * * * *"
alerts:
  - name: Error rate
    metric: errors
    condition: "> 10"
    window: 5m
"#;
        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(config.has_crons());
        assert!(config.has_alerts());
    }
}

#[cfg(test)]
mod health_probe_tests {
    use super::*;

    #[test]
    fn health_probe_defaults_preserve_http_and_detect_portless_workers() {
        let config = HealthCheckConfig::default();
        assert_eq!(config.kind(true), "http");
        assert_eq!(config.kind(false), "process");
        assert_eq!(config.stable_for, 15);
        let legacy: HealthCheckConfig = yaml_serde::from_str("path: /ready").unwrap();
        assert_eq!(legacy.kind(true), "http");
        assert_eq!(legacy.path, "/ready");
    }

    #[test]
    fn health_probe_yaml_accepts_each_kind_and_rejects_misconfiguration() {
        for kind in ["http", "tcp", "process", "exec"] {
            let config: TempsConfig = yaml_serde::from_str(&format!("health:\n  type: {kind}\n  command: [redis-cli, ping]\n  stable_for: 15\n  timeout: 5\n")).unwrap();
            assert!(config.health.unwrap().validate().is_ok());
        }
        for yaml in [
            "type: heartbeat",
            "type: exec",
            "type: process\nstable_for: 0",
            "type: tcp\ntimeout: 0",
            "type: exec\ncommand: ['']",
            "type: http\npath: ready",
            "interval: 0",
        ] {
            let config: HealthCheckConfig = yaml_serde::from_str(yaml).unwrap();
            assert!(config.validate().is_err(), "{yaml}");
        }
        assert!(
            yaml_serde::from_str::<HealthCheckConfig>("type: exec\ncommand: redis-cli ping")
                .is_err()
        );
    }
}
