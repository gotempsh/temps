// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

use super::analytics_identity_mode::AnalyticsIdentityMode;
use super::cloud_analytics_write_mode::CloudAnalyticsWriteMode;
use super::cloud_telemetry_fidelity::CloudTelemetryFidelity;
use super::cloud_telemetry_write_mode::CloudTelemetryWriteMode;
use super::deployment_config::DeploymentConfig;
use super::identical_build_mode::{IdenticalBuildMode, IdenticalBuildScope};
use super::preset::{Preset, PresetConfig};
use super::source_type::SourceType;
use super::types::ProjectType;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "projects")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    /// Repository name (required)
    pub repo_name: String,
    /// Repository owner/namespace (required)
    pub repo_owner: String,
    pub directory: String,
    /// When true, deploy clones only `directory` via git sparse-checkout.
    /// Ignored when `directory` is the repository root. Off by default.
    #[sea_orm(default_value = "false")]
    pub pull_only_root_directory: bool,
    pub main_branch: String,
    /// Preset/framework type (required - every project must have a preset)
    pub preset: Preset,
    /// Preset-specific configuration (e.g., NextJsConfig with custom build commands)
    /// This is typed based on the preset enum variant
    pub preset_config: Option<PresetConfig>,
    /// Deployment configuration (CPU, memory, port, analytics, auto-deploy settings, security)
    /// These serve as defaults for all environments unless overridden
    /// Security settings are in deployment_config.security
    pub deployment_config: Option<DeploymentConfig>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    pub slug: String,
    pub is_deleted: bool,
    pub deleted_at: Option<DBDateTime>,
    pub last_deployment: Option<DBDateTime>,
    pub is_public_repo: bool,
    pub git_url: Option<String>,
    pub git_provider_connection_id: Option<i32>,
    /// Attack mode - when enabled, requires CAPTCHA verification for all visitors
    pub attack_mode: bool,
    /// ADR 066 D1: how Shield acts on verdicts for the project's
    /// environments: `off`, `log`, `selective` or `attack`. Replaces
    /// `attack_mode`, which the API keeps writing for one release.
    #[serde(default = "default_shield_mode")]
    pub shield_mode: String,
    /// ADR-021 Tier 2: opt-in AI summarization of metric alert notifications for
    /// this project. NULL/false = off (the deterministic Tier-1 text is used);
    /// true = enrich with the configured AI provider when one is available.
    pub ai_alert_summaries_enabled: Option<bool>,
    /// ADR-023: opt-in AI debugging chat (e.g. on deployment failures) for this
    /// project. NULL/false = off; true = offer the chat when AI is configured.
    pub ai_debug_chat_enabled: Option<bool>,
    /// Opt-in for the AI propose-then-confirm write-action feature. When false
    /// (the default), the AI may only read data; write-action proposals are
    /// suppressed. Operators enable this per-project via the UI.
    pub ai_write_actions_enabled: bool,
    /// Opt-in for native error-tracking source context. When true, Temps
    /// accepts raw source-file uploads for this project and resolves native
    /// (Go/Rust/etc.) stack frames against them so the error UI shows the
    /// actual source code around each frame. Off by default — uploading
    /// application source is always a deliberate choice.
    #[sea_orm(default_value = "false")]
    pub error_source_context_enabled: bool,
    /// Opt-in Trivy vulnerability scanning of this project's deployed Docker
    /// images (post-deployment scan + daily rescans). Off by default — scanning
    /// costs CPU/time per image and requires the `trivy` binary; project owners
    /// explicitly enable it when they want the coverage.
    #[sea_orm(default_value = "false")]
    pub vulnerability_scanning_enabled: bool,
    /// Where the auto-capture job reads source from, relative to the git
    /// checkout. NULL = default to the deployment's Docker build context (the
    /// directory the image was built from) — the correct root for Dockerfile
    /// deploys and monorepos. Set it to narrow/override that default.
    pub error_source_root: Option<String>,
    /// Enable automatic preview environment creation for each branch
    pub enable_preview_environments: bool,
    /// When true, preview environments auto-created for branches are
    /// configured in on-demand mode (containers stopped after
    /// `preview_envs_idle_timeout_seconds` of inactivity).
    /// Only applies to newly-created previews.
    #[sea_orm(default_value = "false")]
    pub preview_envs_on_demand: bool,
    /// Idle timeout (seconds) applied to on-demand preview environments.
    /// Only used when `preview_envs_on_demand` is true.
    #[sea_orm(default_value = "300")]
    pub preview_envs_idle_timeout_seconds: i32,
    /// Wake timeout (seconds) applied to on-demand preview environments.
    /// Only used when `preview_envs_on_demand` is true.
    #[sea_orm(default_value = "30")]
    pub preview_envs_wake_timeout_seconds: i32,
    /// Source type - determines how deployments are triggered and executed
    /// Defaults to 'git' for backward compatibility
    #[sea_orm(default_value = "git")]
    pub source_type: SourceType,
    /// Product-level project classification. Unlike `source_type`, which
    /// describes how bytes reach the deployer, this distinguishes a regular
    /// application from a versioned template-backed service.
    #[sea_orm(default_value = "server")]
    pub project_type: ProjectType,
    /// Opt-in: accept deployments whose source differs from `source_type`.
    ///
    /// `source_type` stays the project's primary/default source — a Git project
    /// keeps its repository, webhooks and rollback-rebuild behaviour. When this
    /// is true the project will additionally accept an uploaded source archive
    /// (`drop`), so the same project can be shipped from git, a Docker image, or
    /// a local folder. NULL means off.
    pub allow_alternate_sources: Option<bool>,
    /// `hosted`: Temps builds and runs the app. `external`: the app runs
    /// elsewhere and only sends Temps its telemetry; it is never deployed.
    #[sea_orm(default_value = "hosted")]
    pub hosting: super::types::Hosting,
    /// Bounded template provenance: a reviewed bundled slug or the fixed
    /// `custom` marker. Service projects additionally persist their complete,
    /// immutable template release in `service_template`.
    #[serde(skip_serializing)]
    pub template_slug: Option<String>,
    /// Immutable resolved service-template release. Stored as JSONB so an
    /// existing service remains deployable and editable without consulting the
    /// mutable catalog. A `service` project always has one. A `server` or
    /// `static` project has one only when it is a source-built service of an
    /// app template (it then also has a non-blank `template_slug`, enforced
    /// by `projects_service_template_identity`): the release holds its
    /// managed-database bindings, but it is built and deployed like any
    /// other project and is not upgradeable.
    #[serde(skip_serializing)]
    pub service_template: Option<Json>,
    /// GitLab webhook ID returned by POST /projects/:id/hooks when we auto-install
    /// the webhook on repo connect. NULL when not connected to a GitLab repository.
    pub gitlab_webhook_id: Option<i32>,
    /// Encrypted signing token we generated and sent to GitLab as `signing_token`
    /// when creating the webhook. Used to validate incoming webhook payloads.
    /// Never serialized in API responses.
    #[serde(skip_serializing)]
    pub gitlab_webhook_signing_token: Option<String>,
    /// Encrypted HMAC-SHA256 signing token for Gitea webhook signature verification.
    /// Sent as the `secret` field when creating the Gitea repo hook.
    /// Never serialized in API responses (MUST-FIX 5).
    #[serde(skip_serializing)]
    pub gitea_webhook_signing_token: Option<String>,
    /// Repository webhook ID returned by `POST /repos/{owner}/{repo}/hooks`
    /// when we auto-register a webhook for a GitHub connection that is not a
    /// GitHub App (PAT/OAuth). App connections receive pushes through the
    /// App's own webhook and leave this NULL.
    pub github_webhook_id: Option<i64>,
    /// Encrypted HMAC-SHA256 secret sent to GitHub as the repository
    /// webhook's `secret`. Deliveries carrying `X-Hub-Signature-256` are
    /// verified against it. Never serialized in API responses.
    #[serde(skip_serializing)]
    pub github_webhook_signing_token: Option<String>,
    /// Encrypted secret-in-path token for Bitbucket webhook delivery URL.
    /// Embedded in the webhook callback URL path instead of HMAC (Bitbucket
    /// Cloud does not provide HMAC body signing).
    /// Never serialized in API responses (MUST-FIX 5).
    #[serde(skip_serializing)]
    pub bitbucket_webhook_token: Option<String>,
    /// The hook UUID returned by Bitbucket when we auto-registered the webhook
    /// via `POST /2.0/repositories/{workspace}/{slug}/hooks`. Stored so we can
    /// `DELETE` it on disconnect. Bitbucket UUIDs include braces: `{uuid-v4}`.
    /// NULL when no auto-registered hook exists for this project.
    pub bitbucket_webhook_hook_id: Option<String>,
    /// Encrypted secret-in-path token for Generic/Manual git provider webhook URL.
    /// Embedded in the webhook callback URL path.
    /// Never serialized in API responses (MUST-FIX 5).
    #[serde(skip_serializing)]
    pub generic_webhook_token: Option<String>,
    /// ADR-027 Phase 3: whether this project's traces appear in cross-project
    /// discovery results. TRUE (the default) is consistent with the OSS
    /// global-observability model where any OtelRead holder can query any
    /// project's telemetry. Operators who want private-by-default can set this
    /// to FALSE; cross-project links to this project will then be suppressed.
    #[sea_orm(default_value = "true")]
    pub cross_project_trace_sharing: bool,
    /// Whether this project's own app answers Temps' public paths on its
    /// domains. The proxy normally sends `/api/_temps*` (browser analytics,
    /// session replay) and `/api/otel*` (OTLP ingest and queries) to this
    /// instance's console on every hostname, because deployed apps' SDKs post
    /// to their own domain. A project that is itself a Temps console or API
    /// serves those paths, and with this on they reach the project's upstream
    /// instead — so this instance's own analytics and OTLP ingest stop
    /// receiving that project's traffic. Off by default.
    #[sea_orm(default_value = "false")]
    #[serde(default)]
    pub serves_own_temps_api: bool,
    /// Opt-in for AI summarization of API traffic analytics for this project.
    /// NULL/false = off; true = generate an AI summary when AI is configured
    /// and the project calls `GET /projects/{id}/api-analytics/summary`.
    /// Falls back to `null` summary gracefully when no AI provider is configured.
    pub ai_api_traffic_summary_enabled: Option<bool>,
    /// How long (in hours) to retain built Docker images before the nightly
    /// cleanup removes them. NULL means use the system default, sourced from
    /// `AppSettings.image_retention.default_hours` (336 hours / 14 days
    /// out of the box).
    pub image_retention_hours: Option<i32>,
    /// ADR-040 §1: how much of a span may leave this instance for Temps Cloud.
    ///
    /// `metered` (the default for every existing and new project) is exactly
    /// today's behaviour — pseudonymised identifiers, constant span name, no
    /// attributes. `queryable` is a per-project opt-in that ships real span
    /// names, service names, trace/span identifiers and allowlisted attributes
    /// so the data can be read back into the console.
    ///
    /// Not a secret and therefore not encrypted; it is a consent flag, and an
    /// operator must be able to read it back verbatim to know what their
    /// instance is doing.
    #[sea_orm(default_value = "metered")]
    pub cloud_telemetry_fidelity: CloudTelemetryFidelity,
    /// ADR-040 §1: exact-match keys whose span attributes may be mirrored to
    /// Temps Cloud at `queryable` fidelity.
    ///
    /// **Default-deny.** Empty (the default, even after opting into
    /// `queryable`) means no attributes leave at all. Arbitrary span
    /// attributes routinely carry headers, SQL and user identifiers, so this
    /// closes that hazard by construction rather than by operator diligence.
    /// Matching is exact — no prefixes, no globs — so a broad pattern cannot
    /// quietly widen egress later.
    #[sea_orm(default_value = "{}")]
    pub cloud_telemetry_attribute_allowlist: Vec<String>,
    /// ADR-041 §1: whether this project's spans are stored on this instance at
    /// all, or written straight to Temps Cloud through the durable outbox.
    ///
    /// `local` (the default for every existing and new project) is exactly
    /// today's behaviour. `cloud` is a per-project opt-in that is only
    /// reachable when `cloud_telemetry_fidelity` is `queryable`, the instance
    /// is linked, and the Cloud telemetry switch is on — a Cloud-primary
    /// project at `metered` fidelity would store nothing readable anywhere.
    ///
    /// This is the operator's *declared intent*. The effective destination can
    /// temporarily differ (quota exhaustion, disconnect, queue overflow); that
    /// history lives in `project_telemetry_write_intervals` (signal_group =
    /// 'spans'), never here.
    #[sea_orm(default_value = "local")]
    pub cloud_telemetry_write_mode: CloudTelemetryWriteMode,
    /// ADR-043 §1: whether this project's analytics events, metrics and proxy
    /// logs are stored on this instance at all, or written straight to Temps
    /// Cloud through the shared durable outbox.
    ///
    /// `local` (the default for every existing and new project) is exactly
    /// today's behaviour — analytics events, OTel metrics, service metrics and
    /// proxy logs go to their local stores (Postgres / TimescaleDB). `cloud`
    /// is a per-project opt-in subject to the same gate as
    /// `cloud_telemetry_write_mode`: `queryable` fidelity, active Cloud link,
    /// and Cloud telemetry switch on.
    ///
    /// This is the operator's *declared intent* for the non-span signal group.
    /// The effective destination history lives in
    /// `project_telemetry_write_intervals` (signal_group = 'analytics').
    #[sea_orm(default_value = "local")]
    pub cloud_analytics_write_mode: CloudAnalyticsWriteMode,
    /// ADR 109 D3: how this project's visitors are told apart. `persistent`
    /// keeps an id in a first-party cookie or `localStorage`; `cookieless`
    /// (the column default for new projects, so nothing is set before
    /// consent unless the operator opts in) stores nothing on the device and
    /// counts visitors by a hash with a daily salt. Projects created before
    /// that default keep `persistent`. On the project row so the proxy reads
    /// it from its route table with no lookup per request.
    #[sea_orm(default_value = "cookieless")]
    #[serde(default)]
    pub analytics_identity_mode: AnalyticsIdentityMode,
    /// Container log ingestion budget for this project's containers, in
    /// lines per second. NULL inherits the platform budget
    /// (`AppSettings.container_logs.ingest_lines_per_sec`); 0 disables it.
    pub log_ingest_lines_per_sec: Option<i32>,
    /// As `log_ingest_lines_per_sec`, in KiB per second.
    pub log_ingest_kib_per_sec: Option<i32>,
    /// Which template instantiation created this project, and for which of
    /// the template's services, so a resumed instantiation can tell its own
    /// project from one that merely holds the planned slug. The row is
    /// inserted with [`pending_instantiation_token`] and switched to the
    /// final [`instantiation_token`] once its environment, variables and
    /// service links exist: the final value therefore means "ours and
    /// complete". NULL for every project created any other way. An internal
    /// ownership marker: never serialized in API responses.
    #[serde(skip_serializing)]
    pub instantiation_token: Option<String>,
    /// Container security: the Linux capabilities this project's containers
    /// get back after `cap_drop: ALL`, as Docker names (`NET_BIND_SERVICE`).
    /// Empty (the default for every existing and new project) is fully
    /// hardened. A CHECK constraint limits it to the allow-list in
    /// `temps_workload::ContainerCapability`; read it through
    /// [`Model::container_capabilities`], never directly. Changed only by
    /// `PUT /projects/{id}/container-security`, which is audited.
    #[sea_orm(default_value = "{}")]
    #[serde(default)]
    pub allowed_capabilities: Vec<String>,
    /// Container security: NULL (the default for every existing and new
    /// project) gives this project's containers a writable root filesystem.
    /// A list makes it read-only except for these folders; read it through
    /// [`Model::read_only_root`], never directly. Changed only by
    /// `PUT /projects/{id}/container-security/read-only-root`, which is
    /// audited.
    #[serde(default)]
    pub read_only_root_paths: Option<Vec<String>>,
    /// Container security: whether a deployment of an image that runs as
    /// root, or whose user cannot be told, is refused. `false`, the default
    /// for every existing and new project, only warns. Changed only by
    /// `PUT /projects/{id}/container-security/refuse-root-images`, which is
    /// audited.
    #[sea_orm(default_value = "false")]
    #[serde(default)]
    pub refuse_root_images: bool,
    /// ADR 114: what this project's builds do when an identical build is
    /// already running. `parallel` (the default for every existing and new
    /// project) builds every time, as before. Changed only by
    /// `PUT /projects/{id}/identical-builds`, which is audited.
    #[sea_orm(default_value = "parallel")]
    #[serde(default)]
    pub identical_build_mode: IdenticalBuildMode,
    /// ADR 114: which builds count as identical for queueing: every build of
    /// the same repository and path (the default) or only builds with the
    /// same full fingerprint. Image reuse always requires the full fingerprint.
    #[sea_orm(default_value = "source")]
    #[serde(default)]
    pub identical_build_scope: IdenticalBuildScope,
}

impl Model {
    /// Fingerprint of what a deployment of this project is built from: where
    /// the code is fetched and how it is turned into what runs. An approval
    /// of a deployment only stands for these (ADR-136), wherever it is
    /// planned.
    pub fn built_from(&self) -> String {
        temps_core::state_fingerprint(&(
            (
                &self.source_type,
                self.git_provider_connection_id,
                self.git_url.as_deref().filter(|url| !url.is_empty()),
                self.is_public_repo,
                &self.repo_owner,
                &self.repo_name,
                &self.main_branch,
            ),
            (
                &self.directory,
                self.pull_only_root_directory,
                &self.preset,
                &self.preset_config,
            ),
        ))
    }

    /// The project's allowed capabilities as typed values, sorted. A stored
    /// value this build does not know (written by a newer version before a
    /// downgrade) is dropped, never passed on: unknown fails closed.
    pub fn container_capabilities(&self) -> Vec<temps_workload::ContainerCapability> {
        // The CHECK constraint keeps unknown values out; only a downgrade
        // under a newer schema can leave one, and it is dropped here.
        let (kept, _dropped) =
            temps_workload::ContainerCapability::from_stored(&self.allowed_capabilities);
        kept.into_iter().collect()
    }

    /// The project's read-only root filesystem opt-in; `None` is a writable
    /// one. A stored folder this build refuses stays read-only.
    pub fn read_only_root(&self) -> Option<temps_workload::ReadOnlyRoot> {
        self.read_only_root_paths
            .as_deref()
            .map(temps_workload::ReadOnlyRoot::from_stored)
    }
}

/// Whether a live project with this id exists: present and not soft-deleted.
///
/// The check project-scoped API endpoints run before they list or create
/// children, so a missing (or mistyped) project is a 404 rather than an
/// empty list or a foreign-key violation surfaced as a 500. One indexed
/// primary-key read.
pub async fn live_project_exists<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
) -> Result<bool, DbErr> {
    use sea_orm::QuerySelect;

    /// Read by column name, so a row carrying more columns decodes too.
    #[derive(sea_orm::FromQueryResult)]
    struct ProjectId {
        #[allow(dead_code, reason = "only the row's presence is used")]
        id: i32,
    }

    let found = Entity::find_by_id(project_id)
        .filter(Column::IsDeleted.eq(false))
        .filter(Column::DeletedAt.is_null())
        .select_only()
        .column(Column::Id)
        .into_model::<ProjectId>()
        .one(db)
        .await?;
    Ok(found.is_some())
}

/// The ownership token stored in [`Model::instantiation_token`] for the
/// project created for `template_service` by instantiation `instantiation_id`.
///
/// One token per (instantiation, service): the partial unique index on the
/// column makes a second project for the same step impossible.
pub fn instantiation_token(instantiation_id: i32, template_service: &str) -> String {
    format!("instantiation:{instantiation_id}:service:{template_service}")
}

/// The value [`Model::instantiation_token`] holds while a project made for an
/// instantiation is still being initialized (its environment, variables and
/// service links are written after the row).
///
/// The row is inserted with this value and only switched to `token` once
/// initialization finished, so the final token proves a *complete* project
/// and this one proves "ours, not finished" -- which a resumed run discards
/// and recreates instead of adopting. It is a different string from every
/// final token (those start with `instantiation:`), so the one unique index
/// covers both spellings and a service can never hold two projects.
pub fn pending_instantiation_token(token: &str) -> String {
    format!("pending:{token}")
}

/// Whether `token` is a value produced by [`pending_instantiation_token`].
pub fn is_pending_instantiation_token(token: &str) -> bool {
    token.starts_with("pending:")
}

/// The mode a project without one runs in (ADR 066 D1), for rows
/// serialised before the column existed.
fn default_shield_mode() -> String {
    "log".to_string()
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::env_vars::Entity")]
    EnvVars,
    #[sea_orm(has_many = "super::environments::Entity")]
    Environments,
    #[sea_orm(
        belongs_to = "super::git_provider_connections::Entity",
        from = "Column::GitProviderConnectionId",
        to = "super::git_provider_connections::Column::Id"
    )]
    GitProviderConnection,
}

impl Related<super::env_vars::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::EnvVars.def()
    }
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environments.def()
    }
}

impl Related<super::git_provider_connections::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::GitProviderConnection.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_token_is_never_a_final_token() {
        let token = instantiation_token(7, "backend");
        let pending = pending_instantiation_token(&token);
        assert_ne!(pending, token);
        assert!(is_pending_instantiation_token(&pending));
        assert!(!is_pending_instantiation_token(&token));
    }

    #[test]
    fn a_service_cannot_spell_a_final_token_as_another_pending_one() {
        // Final tokens all start with `instantiation:`, pending ones with
        // `pending:`, whatever the service is called.
        let tricky = instantiation_token(1, "pending:instantiation:1:service:x");
        assert!(!is_pending_instantiation_token(&tricky));
        assert_ne!(
            pending_instantiation_token(&instantiation_token(1, "x")),
            tricky
        );
    }
}
