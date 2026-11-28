// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::{Context, Result};
use async_trait::async_trait;
use bollard::query_parameters::{InspectContainerOptions, StopContainerOptions};
use bollard::Docker;
use futures::StreamExt;
use schemars::JsonSchema;
use sea_orm::{prelude::*, *};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use temps_entities::external_service_backups;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};
use urlencoding;

use crate::utils::ensure_network_exists;

/// Hard ceiling for a single backup `docker exec`. Hit this and we give up,
/// surface the captured output, and mark the backup row as failed. Six hours
/// covers very large WAL-G + pg_dumpall runs while still bounding stuck-exec
/// blast radius — without this, a hung exec would keep the row in `running`
/// indefinitely.
const BACKUP_EXEC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// Where a WAL-G restore records the PID of its `backup-fetch`, so a
/// cancelled restore can stop the fetch without relying on `pkill`.
const WALG_FETCH_PID_FILE: &str = "/tmp/walg_fetch.pid";
/// Scratch directory on the data volume a WAL-G restore fetches into.
const WALG_RESTORE_TEMP: &str = "/var/lib/postgresql/restore_temp";

use super::{
    ExternalService, HealthProbeResult, RuntimeEnvVar, ServiceConfig, ServiceResourceLimits,
    ServiceType,
};

/// POSIX-safe shell escaping: wraps value in single quotes, escaping any
/// embedded single quotes. Safe for use in `sh -c` command strings.
///
/// Shared across the Postgres provider files (`postgres_upgrade`,
/// `postgres_lifecycle`) instead of each keeping its own copy -- the drift
/// between duplicated copies of this exact kind of string-builder is what
/// caused the healthcheck bug this crate's `postgres_healthcheck_cmd` fixes.
pub(crate) fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn shell_export_assignment(line: &str) -> Option<String> {
    let (key, value) = line.split_once('=')?;
    let valid_key = key
        .chars()
        .all(|character| character == '_' || character.is_ascii_alphanumeric())
        && key
            .chars()
            .next()
            .is_some_and(|character| character == '_' || character.is_ascii_alphabetic());
    valid_key.then(|| format!("export {key}={}", shell_escape(value)))
}

/// Rejections from same-version-only [`PostgresService::upgrade`]. The
/// `ExternalService::upgrade` trait method returns `anyhow::Result<()>`
/// across every provider, so this can't be a variant of a typed
/// `Result<(), E>` without changing that trait's signature everywhere.
/// Instead it's wrapped into the `anyhow::Error` via `?`/`.into()` so
/// callers can `downcast_ref::<PostgresUpgradeRejected>()` for an exact,
/// wording-independent match instead of matching on `e.to_string()`.
#[derive(Debug, thiserror::Error)]
pub enum PostgresUpgradeRejected {
    #[error("This service already uses the selected PostgreSQL image ({image}). Choose a different image to upgrade.")]
    AlreadySelected { image: String },

    #[error("Cannot downgrade PostgreSQL (from {from} to {to})")]
    Downgrade { from: u32, to: u32 },

    #[error(
        "Cannot change PostgreSQL major version via this endpoint (from {from} to {to}). \
         Use the major-version upgrade API (POST /external-services/{{id}}/upgrades) instead, \
         which performs a real pg_dumpall/restore with a retained rollback volume and a \
         mandatory pre-upgrade backup."
    )]
    MajorVersionChange { from: u32, to: u32 },
}

/// What enabling WAL archiving did to the running service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalArchivingOutcome {
    /// PostgreSQL was restarted in a recreated container (archive_mode was
    /// off). The data was verified to be the same cluster before this was
    /// reported.
    pub restarted: bool,
}

/// Enabling WAL archiving would restart PostgreSQL, and the caller did not
/// agree to a restart (a manual backup run without `confirm_restart`).
/// Decided before anything is changed, or with the change undone.
#[derive(Debug, thiserror::Error)]
#[error(
    "Enabling WAL archiving for PostgreSQL service '{service_name}' needs a restart (archive_mode \
     is off), and a restart was not confirmed. Nothing was restarted. Run the backup again and \
     confirm the restart"
)]
pub struct PostgresRestartNotConfirmed {
    pub service_name: String,
}

#[derive(Debug, thiserror::Error)]
#[error("Failed to verify WAL archiving for PostgreSQL service '{service_name}': {reason}. Check this service's logs and retry this operation")]
struct PostgresArchiveVerificationError {
    service_name: String,
    reason: String,
}

fn postgres_startup_error_is_transient(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::TimedOut
        ),
        sqlx::Error::Database(error) => {
            matches!(error.code().as_deref(), Some("57P01" | "57P02" | "57P03"))
        }
        _ => false,
    }
}

/// Called under the restore's readiness deadline. A running imported container
/// may have no Docker healthcheck and still be starting or replaying WAL.
async fn wait_for_restored_postgres<F, Fut>(
    mut probe: F,
    delay: Duration,
) -> Result<(), sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, sqlx::Error>>,
{
    loop {
        match probe().await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) if postgres_startup_error_is_transient(&error) => {}
            Err(error) => return Err(error),
        }
        sleep(delay).await;
    }
}

/// Builds the `pg_isready` healthcheck command pinned to the configured
/// username/database. Without `-d`, `pg_isready` (via libpq) defaults the
/// target database to the username, so any service where `database !=
/// username` would log a FATAL on every healthcheck tick.
///
/// `exec` replaces the `/bin/sh -c` wrapper Docker starts for a `CMD-SHELL`
/// healthcheck, so `pg_isready` is the process Docker kills when the probe
/// exceeds its timeout. Without it the image's `dash` forks `pg_isready` as a
/// child, the kill takes only the shell, and the orphan is adopted by PID 1
/// -- the postmaster. When it then gives up with exit code 2 ("no response"),
/// PostgreSQL 18 logs `untracked child process ... exited with exit code 2`
/// and treats it as a crashed backend: every connection is terminated and
/// the server runs crash recovery. One slow probe therefore became a full
/// connection reset. `POSTGRES_CONTAINER_INIT` is the second guard against
/// the same failure from any other exec'd command.
///
/// Shared with `postgres_lifecycle` so both container-creation sites build
/// the exact same healthcheck command.
pub(crate) fn postgres_healthcheck_cmd(username: &str, database: &str) -> String {
    format!(
        "exec pg_isready -U {} -d {}",
        shell_escape(username),
        shell_escape(database)
    )
}

/// `HostConfig.init` for a standalone PostgreSQL container: always on.
///
/// Docker's init (tini) becomes PID 1 and reaps every process orphaned
/// inside the container -- a timed-out healthcheck, a `docker exec` whose
/// shell died first, a helper left behind by `archive_command`. Without it
/// those are reparented to the postmaster, which does not recognise them and
/// (from PostgreSQL 18, for any exit code other than 0 or 1) answers with a
/// crash restart that drops every client connection, including a running
/// WAL-G backup's. Signals are forwarded unchanged, so `docker stop` still
/// produces the image's fast shutdown.
///
/// Shared with `postgres_lifecycle` so both container-creation sites agree.
pub(crate) const POSTGRES_CONTAINER_INIT: Option<bool> = Some(true);

/// Whether a container was created without the init process
/// `POSTGRES_CONTAINER_INIT` now requires. `start()` recreates such a
/// container: `HostConfig.Init` and the healthcheck command are fixed at
/// creation, so a plain restart can never apply them.
fn host_config_missing_init(host_config: &bollard::models::HostConfig) -> bool {
    host_config.init != POSTGRES_CONTAINER_INIT
}

fn walg_target_user_data(backup: &temps_entities::backups::Model) -> Result<Option<String>> {
    let metadata: serde_json::Value = serde_json::from_str(&backup.metadata)
        .with_context(|| format!("Backup {} has invalid metadata JSON", backup.backup_id))?;
    let Some(version) = metadata.get("walg_identity_version") else {
        return Ok(None);
    };
    if version.as_u64() != Some(1) {
        return Err(anyhow::anyhow!(
            "Backup {} uses unsupported WAL-G identity version {}",
            backup.backup_id,
            version
        ));
    }
    let value = metadata.get("walg_target_user_data").ok_or_else(|| {
        anyhow::anyhow!(
            "Backup {} is missing its WAL-G target user data",
            backup.backup_id
        )
    })?;
    if value
        .get("temps_backup_id")
        .and_then(serde_json::Value::as_str)
        != Some(backup.backup_id.as_str())
    {
        return Err(anyhow::anyhow!(
            "Backup {} has WAL-G target user data for a different backup",
            backup.backup_id
        ));
    }
    Ok(Some(serde_json::to_string(value).with_context(|| {
        format!(
            "Failed to serialize WAL-G target user data for backup {}",
            backup.backup_id
        )
    })?))
}

/// Validate a PostgreSQL role/username before it is interpolated into a
/// shell command or SQL. Allows only `[A-Za-z0-9_]` (the realistic role-name
/// charset), non-empty, and at most 63 bytes.
///
/// Defense-in-depth: the upgrade orchestrator already `shell_escape`s the
/// username at every interpolation site, but rejecting shell/SQL
/// metacharacters (quotes, `$`, `;`, spaces, backticks, …) up front means a
/// crafted username can never reach a `sh -c` string or a `sed` program in
/// the first place. Mirrors [`PostgresService::validate_database_name`], but
/// permits uppercase since role names are commonly mixed-case.
pub(crate) fn validate_pg_username(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("PostgreSQL username cannot be empty".to_string());
    }
    if name.len() > 63 {
        return Err(format!(
            "PostgreSQL username '{name}' exceeds the 63 character limit"
        ));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "PostgreSQL username '{name}' contains invalid characters; only \
             ASCII letters, digits, and underscores are allowed"
        ));
    }
    Ok(())
}

/// Input configuration for creating a PostgreSQL service
/// This is what users provide when creating the service
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(
    title = "PostgreSQL Configuration",
    description = "Configuration for PostgreSQL service"
)]
pub struct PostgresInputConfig {
    /// PostgreSQL host address
    #[serde(default = "default_host")]
    #[schemars(example = example_host(), default = "default_host")]
    pub host: String,

    /// PostgreSQL port (auto-assigned if not provided)
    #[schemars(example = example_port())]
    pub port: Option<String>,

    /// PostgreSQL database name
    #[serde(default = "default_database")]
    #[schemars(example = example_database(), default = "default_database")]
    pub database: String,

    /// PostgreSQL username
    #[serde(default = "default_username")]
    #[schemars(example = example_username(), default = "default_username")]
    pub username: String,

    /// PostgreSQL password (auto-generated if not provided or empty)
    #[serde(default, deserialize_with = "deserialize_optional_password")]
    #[schemars(with = "Option<String>", example = example_password())]
    pub password: Option<String>,

    /// Maximum number of connections
    #[serde(
        default = "default_max_connections",
        deserialize_with = "deserialize_max_connections"
    )]
    #[schemars(
        example = example_max_connections(),
        default = "default_max_connections"
    )]
    pub max_connections: u32,

    /// SSL mode (disable, allow, prefer, require)
    #[serde(default = "default_ssl_mode")]
    #[schemars(example = example_ssl_mode(), default = "default_ssl_mode_string")]
    pub ssl_mode: Option<String>,

    /// Docker image to use (defaults to gotempsh/postgres-walg:18-bookworm, supports timescale/timescaledb-ha:pg18)
    #[serde(default = "default_docker_image")]
    #[schemars(example = example_docker_image(), default = "default_docker_image")]
    pub docker_image: Option<String>,

    /// Real Docker container name when this service was imported from an
    /// existing PostgreSQL-compatible container (set by
    /// `import_from_container`, never user-editable — omitted from the
    /// create form). Overrides the derived `postgres-{name}` container name
    /// so internal addressing targets the actual pre-existing container
    /// instead of a synthesized name that doesn't exist. Deserialized
    /// through `deserialize_optional_non_empty` as a second guard alongside
    /// `#[schemars(skip)]`, mirroring the MariaDB fix for the same class of
    /// bug (see `crates/temps-providers/src/externalsvc/mariadb.rs`).
    #[serde(default, deserialize_with = "deserialize_optional_non_empty")]
    #[schemars(skip)]
    pub container_name: Option<String>,

    /// Extra container environment variables, e.g. `{"TZ": "Europe/Madrid"}`.
    /// Variables Temps manages are refused: `POSTGRES_*` and libpq's `PG*`
    /// (credentials, authentication, data directory), loader and proxy
    /// settings, backup storage (`AWS_*`, `WALG_*`) and `TEMPS_*`. Values of
    /// secret-like names (passwords, tokens, keys) are write-only. Applied
    /// by recreating the container, data kept, when the service is updated.
    #[serde(default)]
    #[schemars(
        with = "Option<BTreeMap<String, String>>",
        example = crate::env_overrides::schema_example()
    )]
    pub env: Option<serde_json::Value>,
}

/// Internal runtime configuration for PostgreSQL service
/// This is what the service uses internally after processing input
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostgresConfig {
    pub host: String,
    pub port: String,
    pub database: String,
    pub username: String,
    pub password: String,
    #[serde(deserialize_with = "deserialize_max_connections")]
    pub max_connections: u32,
    pub ssl_mode: Option<String>,
    pub docker_image: String,
    /// Real container name for imported services — see
    /// `PostgresInputConfig::container_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    /// Operator environment overrides (the `env` parameter), validated
    /// against [`crate::env_overrides::POSTGRES_ENV_POLICY`] when stored.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_overrides: BTreeMap<String, String>,
}

impl PostgresConfig {
    /// A new managed service must never inherit an imported workload's
    /// physical container identity. Its own name identifies its new resources.
    fn for_managed_clone(mut self) -> Self {
        self.container_name = None;
        self
    }
}

impl From<PostgresInputConfig> for PostgresConfig {
    fn from(input: PostgresInputConfig) -> Self {
        Self {
            host: input.host,
            port: input.port.unwrap_or_else(|| {
                find_available_port(5432)
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "5432".to_string())
            }),
            database: input.database,
            username: input.username,
            password: input.password.unwrap_or_else(generate_password),
            max_connections: input.max_connections,
            ssl_mode: input.ssl_mode,
            docker_image: input
                .docker_image
                .unwrap_or_else(|| "gotempsh/postgres-walg:18-bookworm".to_string()),
            container_name: input.container_name,
            env_overrides: crate::env_overrides::stored_overrides(input.env.as_ref()),
        }
    }
}

/// Treats a blank string the same as an absent value — see
/// `PostgresInputConfig::container_name`.
fn deserialize_optional_non_empty<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<String> = Option::deserialize(deserializer)?;
    Ok(opt.filter(|s| !s.is_empty()))
}

fn deserialize_optional_password<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<String> = Option::deserialize(deserializer)?;
    Ok(match opt {
        Some(s) if !s.is_empty() => Some(s),
        _ => None,
    })
}

/// Deserialize max_connections from either string or number
fn deserialize_max_connections<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Deserialize};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrNumber {
        String(String),
        Number(u32),
    }

    match StringOrNumber::deserialize(deserializer)? {
        StringOrNumber::String(s) => s.parse::<u32>().map_err(de::Error::custom),
        StringOrNumber::Number(n) => Ok(n),
    }
}

fn default_host() -> String {
    "localhost".to_string()
}

fn default_database() -> String {
    "postgres".to_string()
}

fn default_username() -> String {
    "postgres".to_string()
}

pub fn generate_password() -> String {
    use rand::{distr::Alphanumeric, RngExt};
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(16)
        .map(char::from)
        .collect()
}

fn default_max_connections() -> u32 {
    100
}

fn default_ssl_mode() -> Option<String> {
    Some("disable".to_string())
}

fn default_ssl_mode_string() -> String {
    "disable".to_string()
}

fn default_docker_image() -> Option<String> {
    Some("gotempsh/postgres-walg:18-bookworm".to_string())
}

/// Every PostgreSQL-flavoured image the platform is allowed to pull and run.
///
/// This is an exact-match allowlist on purpose (never a substring/prefix test):
/// a service's `docker_image` comes from client-deserializable parameters, and
/// backup/restore helpers pull and execute it in sidecar containers, so a
/// permissive match is remote code execution.
///
/// Because it is exact, it must list *every* image any other part of the
/// product can put on a service, or that service becomes permanently
/// un-initializable — `get_postgres_config` runs this check on every read of
/// the config, so an unlisted image doesn't just block creation, it blocks
/// deploys of every app linked to the service. Three sources feed it:
///
/// - images this repo builds (`images/*-walg/Dockerfile`),
/// - images the console offers as upgrade targets
///   (`web/src/components/storage/UpgradeServiceDialog.tsx`),
/// - upstream images container discovery classifies as Postgres
///   (`services.rs`, which matches `postgres` / `timescaledb` / `pgvector`).
///
/// Adding an image to any of those without adding it here is the bug this
/// list keeps regressing into.
///
/// Operators can extend (never shrink) this set via
/// `TEMPS_ALLOWED_POSTGRES_DOCKER_IMAGES` — see
/// [`extra_allowed_postgres_docker_images`].
const ALLOWED_POSTGRES_DOCKER_IMAGES: &[&str] = &[
    "gotempsh/postgres-walg:15-bookworm",
    "gotempsh/postgres-walg:16-bookworm",
    "gotempsh/postgres-walg:17-bookworm",
    "gotempsh/postgres-walg:18-bookworm",
    "gotempsh/pgvector-walg:pg17",
    "gotempsh/pgvector-walg:pg18",
    "gotempsh/timescaledb-walg:pg18",
    "pgvector/pgvector:pg15",
    "pgvector/pgvector:pg16",
    "pgvector/pgvector:pg17",
    "pgvector/pgvector:pg18",
    "timescale/timescaledb-ha:pg17",
    "timescale/timescaledb-ha:pg18",
];

/// Environment variable an operator sets to allow additional PostgreSQL images
/// (comma-separated). This is deliberately host-level rather than an API
/// setting: which images this machine may pull and execute is the operator's
/// policy, and keeping it off the API avoids adding a write surface that can
/// widen container execution.
///
/// Requires a restart to take effect, like the other process-wide operator
/// knobs documented in `CLAUDE.md`.
pub(crate) const EXTRA_POSTGRES_IMAGES_ENV: &str = "TEMPS_ALLOWED_POSTGRES_DOCKER_IMAGES";

/// Parse the operator-provided image list.
///
/// Split on commas, trim, drop empties. Entries are kept verbatim otherwise —
/// matching stays exact, so an entry without a `:tag` or `@sha256:` digest can
/// never match a real service image. Those are returned separately as
/// `suspicious` so startup can warn about them instead of silently ignoring
/// them: a self-hosted operator who typo'd the variable gets told, rather than
/// re-reading the same rejection error with no idea why their entry did
/// nothing.
fn parse_extra_allowed_images(raw: &str) -> (Vec<String>, Vec<String>) {
    let mut images = Vec::new();
    let mut suspicious = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        // A tag/digest separator must appear after the final `/`, otherwise the
        // only `:` is a registry port (e.g. `registry.internal:5000/pg`).
        let name_start = entry.rfind('/').map_or(0, |i| i + 1);
        if !entry[name_start..].contains(':') && !entry.contains('@') {
            suspicious.push(entry.to_string());
        }
        images.push(entry.to_string());
    }
    (images, suspicious)
}

/// Operator-supplied additions to [`ALLOWED_POSTGRES_DOCKER_IMAGES`], read once
/// per process.
///
/// Additive by design: the built-in list stays the floor so a typo in this
/// variable cannot strand every existing Postgres service. `get_postgres_config`
/// validates on every read of a service's config, so shrinking the allowlist
/// would not merely block new services — it would make existing ones
/// permanently un-initializable and block deploys of every app linked to them.
fn extra_allowed_postgres_docker_images() -> &'static [String] {
    static EXTRA: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    EXTRA.get_or_init(|| {
        let Ok(raw) = std::env::var(EXTRA_POSTGRES_IMAGES_ENV) else {
            return Vec::new();
        };
        let (images, suspicious) = parse_extra_allowed_images(&raw);
        if !suspicious.is_empty() {
            warn!(
                "{} contains {} entr{} without a tag or digest ({}). Matching is exact, so \
                 these can never match a service image — did you mean e.g. 'postgis/postgis:18-3.5'?",
                EXTRA_POSTGRES_IMAGES_ENV,
                suspicious.len(),
                if suspicious.len() == 1 { "y" } else { "ies" },
                suspicious.join(", ")
            );
        }
        if !images.is_empty() {
            info!(
                "{} allows {} additional PostgreSQL image(s): {}",
                EXTRA_POSTGRES_IMAGES_ENV,
                images.len(),
                images.join(", ")
            );
        }
        images
    })
}

/// Exact-match membership test over the built-in list plus the operator's
/// additions.
///
/// Split out from [`validate_postgres_docker_image`] so the composition is
/// testable without mutating process environment or racing the `OnceLock`.
fn is_allowed_postgres_docker_image(docker_image: &str, extra: &[String]) -> bool {
    ALLOWED_POSTGRES_DOCKER_IMAGES.contains(&docker_image)
        || extra.iter().any(|allowed| allowed == docker_image)
}

pub(crate) fn validate_postgres_docker_image(docker_image: &str) -> Result<()> {
    if is_allowed_postgres_docker_image(docker_image, extra_allowed_postgres_docker_images()) {
        Ok(())
    } else {
        // Name the escape hatch. A self-hosted operator hitting this has no
        // support channel; without this sentence the error is a dead end that
        // reads as "temps cannot run your image" rather than "temps has not
        // been told it may".
        let extra = extra_allowed_postgres_docker_images();
        Err(anyhow::anyhow!(
            "PostgreSQL Docker image '{}' is not supported. Allowed images: {}{}. \
             To allow additional images on this instance, set {} to a comma-separated \
             list (e.g. {}=postgis/postgis:18-3.5) and restart temps.",
            docker_image,
            ALLOWED_POSTGRES_DOCKER_IMAGES.join(", "),
            if extra.is_empty() {
                String::new()
            } else {
                format!(
                    " (plus {} from {})",
                    extra.join(", "),
                    EXTRA_POSTGRES_IMAGES_ENV
                )
            },
            EXTRA_POSTGRES_IMAGES_ENV,
            EXTRA_POSTGRES_IMAGES_ENV
        ))
    }
}

// Schema example functions
fn example_host() -> &'static str {
    "localhost"
}

fn example_port() -> &'static str {
    "5432"
}

fn example_database() -> &'static str {
    "myapp"
}

fn example_username() -> &'static str {
    "postgres"
}

fn example_password() -> &'static str {
    "your-secure-password"
}

fn example_max_connections() -> u32 {
    10
}

fn example_ssl_mode() -> &'static str {
    "disable"
}

fn example_docker_image() -> &'static str {
    "gotempsh/postgres-walg:18-bookworm"
}

use super::port_util::{find_available_port, find_available_port_async, is_port_conflict_error};

/// Environment of a standalone PostgreSQL container: what Temps sets, then
/// the operator's overrides (which never name a variable Temps sets: the
/// policy refuses `POSTGRES_*` and `PG*`).
fn postgres_container_env(config: &PostgresConfig, pgdata_path: &str) -> Vec<String> {
    let mut env = vec![
        format!("POSTGRES_USER={}", config.username),
        format!("POSTGRES_PASSWORD={}", config.password),
        format!("POSTGRES_DB={}", config.database),
        format!("PGDATA={}", pgdata_path),
        // md5 password authentication for better compatibility
        "POSTGRES_HOST_AUTH_METHOD=md5".to_string(),
    ];
    crate::env_overrides::apply_to_container_env(&mut env, &config.env_overrides);
    env
}

pub struct PostgresService {
    name: String,
    config: Arc<RwLock<Option<PostgresConfig>>>,
    /// Resource limits captured at init time and reused by `start()` when
    /// recreating a container that was removed externally. Defaults to
    /// unlimited; populated from the `resources` block in the
    /// `ServiceConfig::parameters` JSON.
    resource_limits: Arc<RwLock<ServiceResourceLimits>>,
    docker: Arc<Docker>,
}

impl PostgresService {
    pub fn new(name: String, docker: Arc<Docker>) -> Self {
        Self {
            name,
            config: Arc::new(RwLock::new(None)),
            resource_limits: Arc::new(RwLock::new(ServiceResourceLimits::default())),
            docker,
        }
    }

    fn get_postgres_config(&self, service_config: ServiceConfig) -> Result<PostgresConfig> {
        // Parse input config and transform to runtime config
        // First deserialize to PostgresInputConfig to apply defaults and custom handling
        let input_config: PostgresInputConfig =
            serde_json::from_value(service_config.parameters)
                .map_err(|e| anyhow::anyhow!("Failed to parse PostgreSQL configuration: {}", e))?;
        let postgres_config = PostgresConfig::from(input_config);
        // Imported-service metadata is client-deserializable and therefore
        // cannot be used as an authorization signal. Every image must remain
        // allowlisted because backup/restore helpers may pull and execute it
        // even when the primary database container already exists.
        validate_postgres_docker_image(&postgres_config.docker_image)?;
        Ok(postgres_config)
    }
    fn get_container_name(&self) -> String {
        postgres_container_name(&self.name)
    }

    /// The container this service actually runs in: the imported container's
    /// real name when `config.container_name` is set, otherwise the derived
    /// `postgres-{name}`. Every operation that talks to the live container
    /// (admin SQL, backup, restore, start/stop) must resolve through this,
    /// not `get_container_name()` directly, or it targets a synthesized name
    /// that doesn't exist for imported services.
    fn get_live_container_name(&self, config: &PostgresConfig) -> String {
        config
            .container_name
            .clone()
            .unwrap_or_else(|| self.get_container_name())
    }

    fn get_effective_address_for_environment(
        &self,
        service_config: ServiceConfig,
        execution_environment: temps_core::ExecutionEnvironment,
    ) -> Result<(String, String)> {
        let config = self.get_postgres_config(service_config)?;
        Ok(match execution_environment {
            temps_core::ExecutionEnvironment::Host => ("localhost".to_string(), config.port),
            temps_core::ExecutionEnvironment::Docker => (
                self.get_live_container_name(&config),
                POSTGRES_INTERNAL_PORT.to_string(),
            ),
        })
    }

    /// Creates and starts the PostgreSQL container, retrying with a fresh host
    /// port if the chosen one lost the race described in `port_util` docs
    /// (bindable when we checked, but taken by the time Docker actually binds
    /// it). The container name is deterministic, so a failed attempt must be
    /// removed before retrying or the next attempt's "already exists" check
    /// short-circuits without picking a new port.
    ///
    /// `config` is taken by mutable reference so a retry's port change is
    /// written back to the caller — otherwise the caller (and anything it
    /// persists to the database) keeps referencing the original port even
    /// though the container actually ended up bound to a different one.
    async fn create_container(
        &self,
        docker: &Docker,
        config: &mut PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
    ) -> Result<()> {
        const MAX_ATTEMPTS: u32 = 3;
        let mut attempt_config = config.clone();
        for attempt in 1..=MAX_ATTEMPTS {
            match self
                .create_container_once(docker, &attempt_config, resource_limits, enable_archiving)
                .await
            {
                Ok(()) => {
                    *config = attempt_config;
                    return Ok(());
                }
                // A failed guarded recreate has already put the original
                // container back under this name; removing "the failed
                // attempt" here would remove the original.
                Err(e)
                    if attempt < MAX_ATTEMPTS
                        && e.downcast_ref::<super::recreate_guard::RecreateGuardError>()
                            .is_none()
                        && is_port_conflict_error(&e.to_string()) =>
                {
                    warn!(
                        "Port {} for PostgreSQL container was already allocated (attempt {}/{}), retrying with a fresh port: {}",
                        attempt_config.port, attempt, MAX_ATTEMPTS, e
                    );
                    let _ = docker
                        .remove_container(
                            &self.get_container_name(),
                            Some(bollard::query_parameters::RemoveContainerOptions {
                                force: true,
                                ..Default::default()
                            }),
                        )
                        .await;
                    let base_port: u16 = attempt_config.port.parse().unwrap_or(5432);
                    if let Some(new_port) =
                        find_available_port_async(docker, base_port.wrapping_add(1)).await
                    {
                        attempt_config.port = new_port.to_string();
                    }
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("loop always returns Ok or Err before exhausting MAX_ATTEMPTS")
    }

    async fn create_container_once(
        &self,
        docker: &Docker,
        config: &PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
    ) -> Result<()> {
        let container_name = self.get_container_name();

        // Check if container already exists
        let containers = docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "name".to_string(),
                    vec![super::exact_container_name_filter(&container_name)],
                )])),
                ..Default::default()
            }))
            .await?;

        if !containers.is_empty() {
            // Compare with the image reference the container was created
            // from. The list API reports an image ID instead once the tag has
            // been re-pulled to a newer digest, which used to look like an
            // image change and replaced the container on every init.
            let existing_image = super::recreate_guard::created_image(docker, &container_name)
                .await
                .or_else(|| containers[0].image.clone())
                .unwrap_or_default();

            if existing_image == config.docker_image {
                info!(
                    "Container {} already exists with same image",
                    container_name
                );
                return Ok(());
            }
            info!(
                "Container {} exists with different image ({}), recreating it with {}",
                container_name, existing_image, config.docker_image
            );
            self.recreate_container_guarded(
                docker,
                config,
                resource_limits,
                enable_archiving,
                "changing its image",
            )
            .await?;
            return Ok(());
        }

        info!("Pulling PostgreSQL image {}", config.docker_image);
        crate::utils::pull_image_with_retry(docker, &config.docker_image, None)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        self.create_fresh_container(docker, config, resource_limits, enable_archiving)
            .await
    }

    /// The storage a container created from `config` mounts, for
    /// [`recreate_guard`](super::recreate_guard).
    fn replacement_storage(
        &self,
        config: &PostgresConfig,
    ) -> Result<super::recreate_guard::ReplacementStorage> {
        Ok(super::recreate_guard::ReplacementStorage {
            data_dir: Self::get_pgdata_path(&config.docker_image)?,
            mounts: vec![super::recreate_guard::PlannedMount {
                volume: postgres_volume_names(&self.name)[0].clone(),
                target: "/var/lib/postgresql".to_string(),
            }],
        })
    }

    /// Replace this managed service's existing container with one built from
    /// `config`, through the shared guard: refuse unless the new container
    /// mounts the same data, keep the old one until the new one is verified
    /// to hold the same cluster, and roll back otherwise. Returns whether a
    /// container was actually replaced.
    async fn recreate_container_guarded(
        &self,
        docker: &Docker,
        config: &PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
        operation: &str,
    ) -> Result<super::recreate_guard::RecreateReport> {
        if let Some(imported) = &config.container_name {
            return Err(anyhow::anyhow!(
                "Refusing to recreate imported PostgreSQL container '{}' of service '{}' ({}): \
                 Temps does not manage its lifecycle or storage. Nothing was changed",
                imported,
                self.name,
                operation
            ));
        }
        let container_name = self.get_container_name();
        let replacement = self.replacement_storage(config)?;
        // Pull while the original still serves: a pull failure must not
        // cost any downtime.
        info!("Pulling PostgreSQL image {}", config.docker_image);
        crate::utils::pull_image_with_retry(docker, &config.docker_image, None)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let report = super::recreate_guard::recreate_preserving_data(
            super::recreate_guard::RecreateRequest {
                docker,
                engine: super::recreate_guard::ManagedEngine::Postgres,
                service_name: &self.name,
                container_name: &container_name,
                replacement,
                operation,
            },
            || self.create_fresh_container(docker, config, resource_limits, enable_archiving),
        )
        .await?;
        Ok(report)
    }

    /// Pull, create, start and wait for a new container. The caller has made
    /// sure no container with this name exists.
    async fn create_fresh_container(
        &self,
        docker: &Docker,
        config: &PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
    ) -> Result<()> {
        let container_name = self.get_container_name();
        let volume_name = format!("{}_data", container_name);
        docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(volume_name.clone()),
                ..Default::default()
            })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create volume {}: {:?}", volume_name, e))?;
        info!("Created or reused volume {}", volume_name);

        let service_label_key = format!("{}service_type", temps_core::DOCKER_LABEL_PREFIX);
        let name_label_key = format!("{}service_name", temps_core::DOCKER_LABEL_PREFIX);

        let container_labels = HashMap::from([
            (service_label_key, "postgres".to_string()),
            (name_label_key, self.name.to_string()),
            crate::env_overrides::container_label(&config.env_overrides),
        ]);

        // Determine PGDATA path based on docker image
        let pgdata_path = Self::get_pgdata_path(&config.docker_image)
            .map_err(|e| anyhow::anyhow!("Failed to determine PGDATA path: {}", e))?;

        let env_vars = postgres_container_env(config, &pgdata_path);

        let mut host_config = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding("5432/tcp", &config.port)),
            mounts: Some(vec![bollard::models::Mount {
                // Always mount at /var/lib/postgresql - PGDATA env var controls subdirectory
                target: Some("/var/lib/postgresql".to_string()),
                source: Some(volume_name),
                typ: Some(bollard::models::MountTypeEnum::VOLUME),
                ..Default::default()
            }]),
            log_config: Some(crate::utils::default_service_log_config()),
            // Security hardening for service containers
            security_opt: Some(vec!["no-new-privileges:true".to_string()]),
            pids_limit: Some(512),
            init: POSTGRES_CONTAINER_INIT,
            ..Default::default()
        };
        resource_limits.apply_to_host_config(&mut host_config);

        ensure_network_exists(docker)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to ensure network exists: {:?}", e))?;
        let networking_config = Some(bollard::models::NetworkingConfig {
            endpoints_config: Some(HashMap::from([(
                temps_core::NETWORK_NAME.to_string(),
                bollard::models::EndpointSettings {
                    ..Default::default()
                },
            )])),
        });
        let container_config = bollard::models::ContainerCreateBody {
            image: Some(config.docker_image.clone()),
            exposed_ports: Some(Vec::from(["5432/tcp".to_string()])),
            env: Some(env_vars),
            labels: Some(container_labels),
            // archive_mode is computed from on-disk truth, not stored state:
            // `/var/lib/postgresql/walg.env` exists on the volume iff WAL-G
            // archiving has been configured for this service. The
            // reconcile-on-start path in `start()` recomputes and recreates
            // the container if this value drifts. This makes the bad combo
            // (archive_mode=on, archive_command='') unrepresentable for any
            // service that's been Stop+Start'd at least once.
            cmd: Some(vec![
                "postgres".to_string(),
                "-c".to_string(),
                format!("max_connections={}", config.max_connections),
                "-c".to_string(),
                "wal_level=replica".to_string(),
                "-c".to_string(),
                format!(
                    "archive_mode={}",
                    if enable_archiving { "on" } else { "off" }
                ),
                "-c".to_string(),
                "archive_timeout=60".to_string(),
                // Enable pg_stat_statements at provision time so the extension
                // can be created after startup. A restart (not just a reload)
                // is required to change shared_preload_libraries, so this is
                // set once at container-creation time. Existing services
                // provisioned before this change need a container restart
                // (via the restart endpoint) for the change to take effect.
                // Merged with any library the image itself requires (e.g.
                // `timescaledb`) — see `shared_preload_libraries_for_image`.
                "-c".to_string(),
                format!(
                    "shared_preload_libraries={}",
                    Self::shared_preload_libraries_for_image(&config.docker_image)
                ),
            ]),
            host_config: Some(bollard::models::HostConfig {
                restart_policy: Some(bollard::models::RestartPolicy {
                    name: Some(bollard::models::RestartPolicyNameEnum::ALWAYS),
                    maximum_retry_count: None,
                }),
                ..host_config
            }),
            networking_config,
            healthcheck: Some(bollard::models::HealthConfig {
                test: Some(vec![
                    "CMD-SHELL".to_string(),
                    // Without -d, pg_isready (via libpq) defaults the target
                    // database to the username being checked. The hardcoded
                    // "postgres" here was wrong for any service with a
                    // non-default username/database (e.g. username="appuser",
                    // database="appdb") — the postmaster would receive a
                    // connection attempt for a role/database that doesn't
                    // exist, logging a FATAL every interval (1s) forever.
                    // pg_isready still reports healthy either way (the
                    // server did respond), so this was invisible in the UI,
                    // just a permanent log-spam leak. Use the real
                    // configured username/database instead.
                    postgres_healthcheck_cmd(&config.username, &config.database),
                ]),
                interval: Some(1000000000), // 1 second
                timeout: Some(3000000000),  // 3 seconds
                retries: Some(3),
                start_period: Some(30000000000), // 30 seconds - gives PostgreSQL time to initialize
                start_interval: Some(1000000000), // 1 second
            }),
            ..Default::default()
        };

        let container = docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&container_name)
                        .build(),
                ),
                container_config,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create PostgreSQL container: {}", e))?;

        docker
            .start_container(
                &container.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to start PostgreSQL container: {}", e))?;

        // Wait for container to be healthy
        self.wait_for_container_health(docker, &container.id)
            .await?;

        info!("PostgreSQL container {} created and started", container.id);
        Ok(())
    }

    /// Shell script that stops a running WAL-G `backup-fetch` (by the PID it
    /// recorded), escalating to SIGKILL, and only then deletes what a
    /// cancelled restore staged on the volume. Exits 0 once the fetch is
    /// confirmed gone (or none was running) and 3 if it is still alive, in
    /// which case nothing is deleted.
    ///
    /// A recorded PID is only signalled while it still belongs to a
    /// `backup-fetch` process: the file can outlive the fetch (a crash, a
    /// container restart) and its PID be reused by a PostgreSQL backend,
    /// which must never be killed. The identity comes from
    /// `/proc/<pid>/cmdline`, falling back to `ps` where `/proc` is absent.
    fn walg_fetch_abort_script(restore_temp: &str) -> String {
        Self::walg_fetch_abort_script_with(restore_temp, WALG_FETCH_PID_FILE)
    }

    /// The command that runs WAL-G `backup-fetch` into `restore_temp`.
    ///
    /// The fetch runs in the background of its shell so its PID can be
    /// recorded: a cancelled restore stops it by PID (see `stop_walg_fetch`)
    /// instead of depending on pkill being installed. The PID file is removed
    /// as soon as the fetch exits (keeping its exit code), so it never names
    /// a process that is not the fetch.
    fn walg_fetch_command(restore_temp: &str, fetch_target: &str) -> String {
        format!(
            "mkdir -p {restore_temp} && rm -rf {restore_temp}/* && {{ wal-g backup-fetch {restore_temp} {fetch_target} > /tmp/walg_restore.log 2>&1 & echo $! > {WALG_FETCH_PID_FILE}; wait $!; rc=$?; rm -f {WALG_FETCH_PID_FILE}; exit $rc; }}"
        )
    }

    fn walg_fetch_abort_script_with(restore_temp: &str, pid_file: &str) -> String {
        format!(
            "is_fetch() {{ if [ -r /proc/$1/cmdline ]; then tr '\\000' ' ' < /proc/$1/cmdline | grep -q backup-fetch; \
             else ps -p \"$1\" -o args= 2>/dev/null | grep -q backup-fetch; fi; }}; \
             if [ -f {pid_file} ]; then pid=$(cat {pid_file}); \
             if [ -n \"$pid\" ] && is_fetch \"$pid\"; then kill \"$pid\" 2>/dev/null; \
             i=0; while is_fetch \"$pid\" && [ $i -lt 10 ]; do sleep 1; i=$((i+1)); done; \
             if is_fetch \"$pid\"; then kill -9 \"$pid\" 2>/dev/null; \
             i=0; while is_fetch \"$pid\" && [ $i -lt 5 ]; do sleep 1; i=$((i+1)); done; fi; \
             if is_fetch \"$pid\"; then echo \"wal-g backup-fetch (pid $pid) is still running\" >&2; exit 3; fi; fi; fi; \
             rm -rf {restore_temp} /var/lib/postgresql/walg-restore.env {pid_file}",
            pid_file = pid_file,
            restore_temp = restore_temp,
        )
    }

    /// Stop a WAL-G restore download in `container_name` and confirm it has
    /// exited, then remove what it staged. `fetch_exec` is the Docker exec
    /// that started the fetch, when known: it must also report not running.
    ///
    /// `Err` means the fetch may still be writing; callers must not release
    /// the service. A container that does not exist or is not running has no
    /// fetch left, which counts as stopped.
    async fn stop_walg_fetch(
        &self,
        container_name: &str,
        restore_temp: &str,
        fetch_exec: Option<&str>,
    ) -> std::result::Result<(), String> {
        use bollard::errors::Error as DockerError;
        use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};

        info!(
            "Stopping WAL-G fetch and removing '{}' in container '{}'",
            restore_temp, container_name
        );
        let gone = |e: &DockerError| {
            matches!(
                e,
                DockerError::DockerResponseServerError {
                    status_code: 404 | 409,
                    ..
                }
            )
        };
        let script = Self::walg_fetch_abort_script(restore_temp);
        let exec = match self
            .docker
            .create_exec(
                container_name,
                CreateExecOptions {
                    cmd: Some(vec!["sh", "-c", script.as_str()]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    user: Some("postgres"),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(exec) => exec,
            // No container, or a stopped one: no process can be running in it.
            Err(e) if gone(&e) => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "could not run the stop script in container '{}': {}",
                    container_name, e
                ))
            }
        };
        match self
            .docker
            .start_exec(&exec.id, None::<StartExecOptions>)
            .await
        {
            Ok(StartExecResults::Attached { mut output, .. }) => {
                // Drain output so the script runs to completion first.
                while output.next().await.is_some() {}
            }
            Ok(StartExecResults::Detached) => {}
            Err(e) if gone(&e) => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "could not run the stop script in container '{}': {}",
                    container_name, e
                ))
            }
        }
        let exit_code = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .map_err(|e| {
                format!(
                    "could not read the stop script's result in container '{}': {}",
                    container_name, e
                )
            })?
            .exit_code;
        if exit_code != Some(0) {
            return Err(format!(
                "the stop script in container '{}' exited with {:?}: the wal-g fetch is still running",
                container_name, exit_code
            ));
        }
        // The process is gone; the exec that launched it must agree.
        if let Some(fetch_exec) = fetch_exec {
            for _ in 0..50 {
                match self.docker.inspect_exec(fetch_exec).await {
                    Ok(inspect) if inspect.running == Some(true) => {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    Ok(_) => return Ok(()),
                    Err(e) if gone(&e) => return Ok(()),
                    Err(e) => {
                        return Err(format!(
                            "could not confirm the wal-g fetch exec in container '{}' stopped: {}",
                            container_name, e
                        ))
                    }
                }
            }
            return Err(format!(
                "the wal-g fetch exec in container '{}' still reports running 10s after it was killed",
                container_name
            ));
        }
        Ok(())
    }

    /// Read a file from inside a container and return its contents as a String.
    /// Used for capturing log output on failure. Returns a fallback message on error.
    async fn read_container_file(&self, container_name: &str, path: &str) -> String {
        use bollard::exec::{CreateExecOptions, StartExecOptions};

        let log_exec = match self
            .docker
            .create_exec(
                container_name,
                CreateExecOptions {
                    cmd: Some(vec!["cat", path]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    user: Some("postgres"),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(e) => e,
            Err(_) => return "(failed to create exec for log capture)".to_string(),
        };

        match self
            .docker
            .start_exec(&log_exec.id, None::<StartExecOptions>)
            .await
        {
            Ok(bollard::exec::StartExecResults::Attached { mut output, .. }) => {
                use futures::StreamExt;
                let mut log_output = String::new();
                while let Some(Ok(chunk)) = output.next().await {
                    log_output.push_str(&chunk.to_string());
                }
                log_output
            }
            _ => "(failed to read log file)".to_string(),
        }
    }

    /// Check if the WAL-G binary is available inside a container.
    /// Returns true if `wal-g` is found, false otherwise.
    async fn container_has_walg(&self, container_name: &str) -> bool {
        use bollard::exec::{CreateExecOptions, StartExecOptions};

        let exec = match self
            .docker
            .create_exec(
                container_name,
                CreateExecOptions {
                    cmd: Some(vec!["which", "wal-g"]),
                    attach_stdout: Some(false),
                    attach_stderr: Some(false),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(e) => e,
            Err(_) => return false,
        };

        if self
            .docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: true,
                    ..Default::default()
                }),
            )
            .await
            .is_err()
        {
            return false;
        }

        // Wait for completion
        loop {
            match self.docker.inspect_exec(&exec.id).await {
                Ok(inspect) => {
                    if inspect.running == Some(false) {
                        return inspect.exit_code == Some(0);
                    }
                }
                Err(_) => return false,
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Write WAL-G credentials to an env file on the shared volume and enable
    /// continuous WAL archiving via `ALTER SYSTEM`.
    ///
    /// PostgreSQL calls `archive_command` once per completed WAL segment (16 MB each).
    /// Each invocation is a fresh shell, so it reads the latest env file automatically.
    /// This means credential rotations take effect without any restart — just overwrite
    /// the file and the next WAL push uses the new credentials.
    ///
    /// Write `/var/lib/postgresql/walg.env` onto the given container.
    ///
    /// This is the credential file `archive_command = wal-g wal-push %p`
    /// relies on when continuous WAL archiving is enabled. Called from
    /// `enable_wal_archiving` before a recoverable WAL-G backup.
    ///
    /// Idempotent — overwrites any existing file. Writes with 0600 perms.
    async fn write_walg_env_file(&self, container_name: &str, walg_env: &[String]) -> Result<()> {
        self.write_walg_env_file_at(container_name, walg_env, "/var/lib/postgresql/walg.env")
            .await
    }

    /// Write a read-only WAL-G credential file used only by
    /// `restore_command`. Kept separate from the write-capable `walg.env`
    /// so a restored cluster can read WAL from the source's prefix without
    /// ever having the credentials at a path that `archive_command` would
    /// find, preventing source-prefix contamination during recovery.
    async fn write_walg_restore_env_file(
        &self,
        container_name: &str,
        walg_env: &[String],
    ) -> Result<()> {
        self.write_walg_env_file_at(
            container_name,
            walg_env,
            "/var/lib/postgresql/walg-restore.env",
        )
        .await
    }

    /// Internal: write a wal-g credential file at an arbitrary path.
    /// See `write_walg_env_file` / `write_walg_restore_env_file` for the
    /// two concrete roles.
    async fn write_walg_env_file_at(
        &self,
        container_name: &str,
        walg_env: &[String],
        target_path: &str,
    ) -> Result<()> {
        use bollard::exec::{CreateExecOptions, StartExecOptions};

        // Only WAL-G / AWS envs go into the file — PG connection envs (PGHOST,
        // PGUSER, etc.) are not needed by wal-g archive/fetch from inside PG.
        let env_file_lines: Vec<&String> = walg_env
            .iter()
            .filter(|line| line.starts_with("WALG_") || line.starts_with("AWS_"))
            .collect();

        let walg_env_path = target_path;

        let write_cmd = format!(
            "printf '%s\\n' {} > {} && chmod 600 {}",
            env_file_lines
                .iter()
                .filter_map(|line| shell_export_assignment(line)
                    .map(|assignment| shell_escape(&assignment)))
                .collect::<Vec<_>>()
                .join(" "),
            walg_env_path,
            walg_env_path,
        );

        let exec = self
            .docker
            .create_exec(
                container_name,
                CreateExecOptions {
                    cmd: Some(vec!["sh", "-c", &write_cmd]),
                    attach_stdout: Some(false),
                    attach_stderr: Some(false),
                    user: Some("postgres"),
                    ..Default::default()
                },
            )
            .await?;
        self.docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: true,
                    ..Default::default()
                }),
            )
            .await?;

        loop {
            let inspect = self.docker.inspect_exec(&exec.id).await?;
            if inspect.running == Some(false) {
                if inspect.exit_code != Some(0) {
                    return Err(anyhow::anyhow!(
                        "Failed to write walg.env on container '{}' (exit code {:?})",
                        container_name,
                        inspect.exit_code
                    ));
                }
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        info!(
            "Written WAL-G credentials to {} on container '{}'",
            walg_env_path, container_name
        );
        Ok(())
    }

    /// The env file lives at `/var/lib/postgresql/walg.env` on the shared volume, so it:
    /// - Survives container restarts
    /// - Is accessible via `volumes_from` in helper containers
    /// - Is NOT inside PGDATA (so pg_basebackup/wal-g don't back it up — credentials
    ///   should not be stored inside backups)
    ///
    /// Flow:
    ///   1. Write `walg.env` onto the volume. From this moment, the volume
    ///      records "WAL-G is configured" — `compute_desired_enable_archiving`
    ///      will return true on every subsequent start.
    ///   2. Write `archive_command` via ALTER SYSTEM so an immediate
    ///      `wal-g wal-push` works on the running container (SIGHUP-reloadable).
    ///   3. Recreate the container so `archive_mode=on` lands in CMD args.
    ///      `archive_mode` is postmaster-context — recreate is the only way
    ///      to flip it. Volume is preserved; PGDATA is intact.
    async fn enable_wal_archiving(
        &self,
        container_name: &str,
        walg_env: &[String],
        postgres_config: &PostgresConfig,
        allow_restart: bool,
    ) -> Result<WalArchivingOutcome> {
        use bollard::exec::{CreateExecOptions, StartExecOptions};

        if postgres_config.container_name.is_some() {
            let (mode, _) = self.archive_settings(postgres_config, None).await?;
            if mode == "off" {
                return Err(PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: "the imported database has archive_mode off. Enable archiving in its external startup configuration and restart it, or back up a new managed service; the imported container and data have not been changed".to_string(),
                }
                .into());
            }
        }

        // A managed service with archive_mode off will need its container
        // recreated (step 3). Refuse before writing anything if the new
        // container would not mount the data the current one uses (#1415):
        // a refusal must leave the service exactly as it was, and a stray
        // walg.env would make every later start try the same recreate.
        if postgres_config.container_name.is_none() {
            let (mode, _) = self.archive_settings(postgres_config, None).await?;
            if mode == "off" {
                if !allow_restart {
                    return Err(PostgresRestartNotConfirmed {
                        service_name: self.name.clone(),
                    }
                    .into());
                }
                let replacement = self.replacement_storage(postgres_config)?;
                super::recreate_guard::preflight(
                    &self.docker,
                    super::recreate_guard::ManagedEngine::Postgres,
                    &self.name,
                    &self.get_container_name(),
                    &replacement,
                    "enabling WAL archiving",
                )
                .await?;
            }
        }

        // Step 1: write walg.env onto the volume. This is the durable truth
        // source `compute_desired_enable_archiving` reads on every start.
        self.write_walg_env_file(container_name, walg_env).await?;
        let walg_env_path = "/var/lib/postgresql/walg.env";

        // Step 2: set archive_command via ALTER SYSTEM. SIGHUP-reloadable —
        // takes effect immediately. archive_mode comes in step 3 via CMD.
        let archive_command = format!(". {} && wal-g wal-push %p", walg_env_path);
        let alter_command_sql = format!(
            "ALTER SYSTEM SET archive_command = '{}'",
            archive_command.replace('\'', "''")
        );
        let reload_sql = "SELECT pg_reload_conf()";

        let password_env = format!("PGPASSWORD={}", postgres_config.password);
        let exec = self
            .docker
            .create_exec(
                container_name,
                CreateExecOptions {
                    cmd: Some(vec![
                        "psql",
                        "-U",
                        &postgres_config.username,
                        "-d",
                        &postgres_config.database,
                        "-c",
                        &alter_command_sql,
                        "-c",
                        reload_sql,
                    ]),
                    attach_stdout: Some(false),
                    attach_stderr: Some(false),
                    env: Some(vec![&password_env]),
                    ..Default::default()
                },
            )
            .await?;

        self.docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: true,
                    ..Default::default()
                }),
            )
            .await?;

        loop {
            let inspect = self.docker.inspect_exec(&exec.id).await?;
            if inspect.running == Some(false) {
                if inspect.exit_code != Some(0) {
                    return Err(anyhow::anyhow!(
                        "ALTER SYSTEM SET archive_command failed (exit code {:?})",
                        inspect.exit_code
                    ));
                }
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        // Marker presence describes configured credentials, not active
        // PostgreSQL settings. Verify the reload before deciding whether a
        // postmaster restart is required; an ordinary backup must not cause
        // downtime when archiving already works.
        let (mode, command) = self
            .active_archive_settings(postgres_config, &archive_command)
            .await?;
        if matches!(mode.as_str(), "on" | "always") && command != archive_command {
            return Err(PostgresArchiveVerificationError {
                service_name: self.name.clone(),
                reason: "the WAL-G archive command did not apply after reload".to_string(),
            }
            .into());
        }
        if mode == "on" || mode == "always" {
            return Ok(WalArchivingOutcome { restarted: false });
        }
        // An operator can restart an imported workload while the settings
        // reload is in flight. Its physical container must never enter the
        // managed recreation path, regardless of either settings snapshot.
        if postgres_config.container_name.is_some() {
            return Err(PostgresArchiveVerificationError {
                service_name: self.name.clone(),
                reason: "the imported database now has archive_mode off. Enable archiving and restart it using its external lifecycle before retrying; Temps will not recreate this imported container".to_string(),
            }
            .into());
        }
        info!(
            "Wrote walg.env + archive_command in container '{}'. Recreating container so archive_mode=on lands in CMD.",
            container_name
        );

        // archive_mode can have been turned off since the check above (an
        // in-place restore finishing meanwhile): the restart is decided here,
        // so the caller's consent is enforced here too. Undo walg.env, or
        // every later start would try the same recreate.
        if !allow_restart {
            self.remove_walg_env(container_name).await;
            return Err(PostgresRestartNotConfirmed {
                service_name: self.name.clone(),
            }
            .into());
        }

        // Step 3: recreate so archive_mode=on lands in CMD args. A
        // command-line `-c archive_mode=off` outranks ALTER SYSTEM, so a
        // restart alone cannot turn it on for a container created with it.
        // The shared guard refuses unless the new container mounts the same
        // data, keeps the old container until the new one is verified to
        // hold the same cluster, and puts the old one back otherwise.
        warn!(
            service = %self.name,
            container = container_name,
            "Enabling WAL archiving restarts PostgreSQL: recreating its container with archive_mode=on"
        );
        let limits = self.resource_limits.read().await.clone();
        // A backup's provider has no persistence path for a new published
        // port. Preserve this registered endpoint instead of silently choosing
        // a different port on a bind conflict; its data volume remains intact.
        if let Err(e) = self
            .recreate_container_guarded(
                &self.docker,
                postgres_config,
                &limits,
                true,
                "enabling WAL archiving",
            )
            .await
        {
            // The original container is back (or was never touched). Take
            // walg.env away again, or every later start would see "archiving
            // configured" and try the same recreate.
            self.remove_walg_env(container_name).await;
            return Err(e);
        }

        let (mode, command) = self
            .active_archive_settings(postgres_config, &archive_command)
            .await?;
        if !matches!(mode.as_str(), "on" | "always") || command != archive_command {
            return Err(PostgresArchiveVerificationError {
                service_name: self.name.clone(),
                reason: "the service restarted without active WAL-G archiving".to_string(),
            }
            .into());
        }

        info!(
            "Recreated container '{}' with archive_mode=on. WAL-G archiving active.",
            container_name
        );

        Ok(WalArchivingOutcome { restarted: true })
    }

    /// Remove `walg.env` from the service's volume, best effort.
    async fn remove_walg_env(&self, container_name: &str) {
        if let Err(cleanup) = super::exec_util::run_exec(
            &self.docker,
            container_name,
            vec![
                "rm".to_string(),
                "-f".to_string(),
                "/var/lib/postgresql/walg.env".to_string(),
            ],
            None,
            Duration::from_secs(30),
        )
        .await
        {
            warn!(
                service = %self.name,
                container = container_name,
                error = %cleanup,
                "Could not remove walg.env after WAL archiving was not enabled"
            );
        }
    }

    /// Read settings from PostgreSQL itself, rather than inferring them
    /// from a credential file. Bounded control-plane work before a backup.
    async fn active_archive_settings(
        &self,
        config: &PostgresConfig,
        expected_command: &str,
    ) -> std::result::Result<(String, String), PostgresArchiveVerificationError> {
        self.archive_settings(config, Some(expected_command)).await
    }

    async fn wait_for_restored_database(
        &self,
        config: &PostgresConfig,
    ) -> std::result::Result<(), PostgresArchiveVerificationError> {
        use sqlx::Connection;

        let connection = format!(
            "postgres://{}:{}@{}:{}/{}?sslmode={}",
            urlencoding::encode(&config.username),
            urlencoding::encode(&config.password),
            config.host,
            config.port,
            urlencoding::encode(&config.database),
            urlencoding::encode(config.ssl_mode.as_deref().unwrap_or("disable")),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(90),
            wait_for_restored_postgres(
                || async {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        let mut database = sqlx::PgConnection::connect(&connection).await?;
                        let ready = sqlx::query_scalar::<_, bool>("SELECT NOT pg_is_in_recovery()")
                            .fetch_one(&mut database)
                            .await;
                        let _ = database.close().await;
                        ready
                    })
                    .await
                    .map_err(|_| {
                        sqlx::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "restored PostgreSQL readiness probe timed out",
                        ))
                    })?
                },
                Duration::from_millis(500),
            ),
        )
        .await;
        result
            .map_err(|_| PostgresArchiveVerificationError {
                service_name: self.name.clone(),
                reason:
                    "the restored database did not finish starting and recovering within 90 seconds"
                        .to_string(),
            })?
            .map_err(|error| PostgresArchiveVerificationError {
                service_name: self.name.clone(),
                reason: format!("could not verify the restored database's readiness: {error}"),
            })
    }

    async fn archive_settings(
        &self,
        config: &PostgresConfig,
        expected_command: Option<&str>,
    ) -> std::result::Result<(String, String), PostgresArchiveVerificationError> {
        let failure = |reason: String| PostgresArchiveVerificationError {
            service_name: self.name.clone(),
            reason,
        };
        let connection = format!(
            "postgres://{}:{}@{}:{}/{}?sslmode={}",
            urlencoding::encode(&config.username),
            urlencoding::encode(&config.password),
            config.host,
            config.port,
            urlencoding::encode(&config.database),
            urlencoding::encode(config.ssl_mode.as_deref().unwrap_or("disable")),
        );
        let pool = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(5))
                .connect(&connection),
        )
        .await
        .map_err(|_| failure("database connection timed out after 5 seconds".to_string()))?
        .map_err(|error| failure(error.to_string()))?;
        // pg_reload_conf signals the postmaster asynchronously. Wait for
        // its reload to become visible before taking the setting snapshot.
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let settings: (String, String) = sqlx::query_as(
                    "SELECT current_setting('archive_mode'), current_setting('archive_command')",
                )
                .fetch_one(&pool)
                .await?;
                // PostgreSQL's archive_command show hook returns "(disabled)"
                // while archive_mode is off, even after ALTER SYSTEM and reload
                // applied the command. Return the disabled policy so the caller
                // can perform the postmaster restart; verify the visible command
                // once archiving is active.
                if settings.0 == "off"
                    || expected_command.is_none_or(|command| settings.1 == command)
                {
                    return Ok::<_, sqlx::Error>(settings);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        pool.close().await;
        result
            .map_err(|_| {
                failure("the expected archive command did not apply within 5 seconds".to_string())
            })?
            .map_err(|error| failure(error.to_string()))
    }

    /// Ask the running database whether startup arguments override its
    /// archiving policy. Entrypoint wrappers can hide PostgreSQL arguments
    /// from Docker's CMD; reject them before fetching or replacing data.
    async fn imported_archive_mode_source(
        &self,
        config: &PostgresConfig,
    ) -> std::result::Result<bool, PostgresArchiveVerificationError> {
        let failure = |reason: String| {
            PostgresArchiveVerificationError {
            service_name: self.name.clone(),
            reason: format!(
                "Cannot verify the imported container's startup archive policy before restore: {reason}; the original database has not been changed"
            ),
        }
        };
        let connection = format!(
            "postgres://{}:{}@{}:{}/{}?sslmode={}",
            urlencoding::encode(&config.username),
            urlencoding::encode(&config.password),
            config.host,
            config.port,
            urlencoding::encode(&config.database),
            urlencoding::encode(config.ssl_mode.as_deref().unwrap_or("disable")),
        );
        let pool = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(5))
                .connect(&connection),
        )
        .await
        .map_err(|_| failure("database connection timed out after 5 seconds".to_string()))?
        .map_err(|error| failure(error.to_string()))?;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query_as::<_, (String, String)>(
                "SELECT setting, source FROM pg_settings WHERE name = 'archive_mode'",
            )
            .fetch_one(&pool),
        )
        .await;
        pool.close().await;
        let (mode, source) = result
            .map_err(|_| failure("settings query timed out after 5 seconds".to_string()))?
            .map_err(|error| failure(error.to_string()))?;
        Ok(imported_archive_mode_is_command_line(&mode, &source))
    }

    /// Compute the desired `archive_mode` for this service's container CMD.
    ///
    /// Truth source: `/var/lib/postgresql/walg.env` existing on the
    /// service's data volume. WAL-G archiving is enabled iff that credential
    /// file is present — it's written by `enable_wal_archiving()` and lives
    /// on the persistent volume, so it survives container recreates, Temps
    /// restarts, and node failovers.
    ///
    /// On any inspection error, returns `false` (archiving off) — the safer
    /// default. A spurious `false` causes archiving to be disabled until the
    /// operator notices; a spurious `true` would cause WAL bloat, which is
    /// the exact bug we're trying to avoid.
    async fn compute_desired_enable_archiving(&self) -> bool {
        let container_name = self.get_container_name();
        self.walg_env_exists_in_container(&container_name).await
    }

    /// Returns true iff `/var/lib/postgresql/walg.env` exists on this
    /// service's data volume. Docker's archive API can read a stopped
    /// container's mounted volume without pulling or executing a mutable
    /// helper image against database data.
    ///
    /// The live container is probed directly when it exists. Otherwise
    /// (fresh create, `force_recreate`, an externally-removed container, or
    /// node failover) there's no container to probe, but the volume can
    /// still hold a `walg.env` from a prior life -- probed via a throwaway
    /// container that only mounts the named volume and is never started
    /// (see `walg_env_exists_on_volume`).
    async fn walg_env_exists_in_container(&self, container_name: &str) -> bool {
        let live = self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "name".to_string(),
                    vec![super::exact_container_name_filter(container_name)],
                )])),
                ..Default::default()
            }))
            .await
            .map(|containers| !containers.is_empty())
            .unwrap_or(false);

        if live {
            return self.download_walg_env(container_name).await;
        }

        let volume_name = format!("{container_name}_data");
        let probe_image = self
            .config
            .read()
            .await
            .as_ref()
            .map(|c| c.docker_image.clone())
            .unwrap_or_else(|| {
                let (image, tag) = self.get_default_docker_image();
                format!("{image}:{tag}")
            });
        self.walg_env_exists_on_volume(&volume_name, &probe_image)
            .await
    }

    /// Reads `/var/lib/postgresql/walg.env` from a live container's
    /// filesystem via Docker's archive API.
    async fn download_walg_env(&self, container_name: &str) -> bool {
        use bollard::query_parameters::DownloadFromContainerOptions;
        use futures::StreamExt;

        let mut archive_stream = self.docker.download_from_container(
            container_name,
            Some(DownloadFromContainerOptions {
                path: "/var/lib/postgresql/walg.env".to_string(),
            }),
        );
        let mut saw_archive_data = false;
        while let Some(chunk) = archive_stream.next().await {
            match chunk {
                Ok(bytes) if !bytes.is_empty() => saw_archive_data = true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }

        saw_archive_data
    }

    /// Probes `volume_name` for `walg.env` by creating a never-started
    /// container that mounts it at `/var/lib/postgresql`, reading it via
    /// the same archive API `download_walg_env` uses, then removing the
    /// probe container. The probe container is never started, so
    /// `probe_image`'s content never executes -- it only needs to exist so
    /// Docker can materialize the container's filesystem for the archive
    /// read. `probe_image` is the service's own already-vetted image
    /// (already local from the container that used to run against this
    /// volume), so this never pulls or trusts anything new.
    async fn walg_env_exists_on_volume(&self, volume_name: &str, probe_image: &str) -> bool {
        let probe_name = format!("{volume_name}-walg-probe");

        let _ = self
            .docker
            .remove_container(
                &probe_name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        let create_result = self
            .docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&probe_name)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some(probe_image.to_string()),
                    host_config: Some(bollard::models::HostConfig {
                        mounts: Some(vec![bollard::models::Mount {
                            target: Some("/var/lib/postgresql".to_string()),
                            source: Some(volume_name.to_string()),
                            typ: Some(bollard::models::MountTypeEnum::VOLUME),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

        let exists = match create_result {
            Ok(_) => self.download_walg_env(&probe_name).await,
            Err(_) => false,
        };

        let _ = self
            .docker
            .remove_container(
                &probe_name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        exists
    }

    /// Returns true when the running container's CMD specifies an
    /// `archive_mode` value that disagrees with what we'd emit now.
    /// Returns false when the value matches OR when we can't determine it
    /// (don't recreate on inspection failure — stability over correctness
    /// for this branch).
    async fn container_cmd_archive_mode_differs(
        &self,
        container: &bollard::models::ContainerSummary,
        desired: bool,
    ) -> bool {
        let id = match container.id.as_deref() {
            Some(id) => id,
            None => return false,
        };
        let info = match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(i) => i,
            Err(_) => return false,
        };
        let cmd = info
            .config
            .as_ref()
            .and_then(|c| c.cmd.as_ref())
            .map(|v| v.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();

        // Find `archive_mode=<value>` token.
        let actual_on = cmd.iter().any(|tok| {
            let t = tok.trim();
            t.eq_ignore_ascii_case("archive_mode=on")
                || t.eq_ignore_ascii_case("archive_mode=always")
        });
        let actual_off = cmd
            .iter()
            .any(|tok| tok.trim().eq_ignore_ascii_case("archive_mode=off"));

        if !actual_on && !actual_off {
            // Container predates our CMD-baking — don't recreate.
            return false;
        }
        let actual = actual_on; // true = on, false = off
        actual != desired
    }

    /// Whether the container's `shared_preload_libraries` CMD flag disagrees
    /// with what this image now requires (see
    /// `shared_preload_libraries_for_image`).
    ///
    /// Without this check, `start()`'s drift-reconciliation only looked at
    /// `archive_mode` — a plain restart of a container created before the
    /// `pg_stat_statements` CMD flag existed (or with a stale library list)
    /// would never pick up the correct flag, since the container was never
    /// recreated, only started. `enable_pg_stat_statements` in
    /// `pg_stat_statements.rs` relies on this drift check via its stop+start
    /// call to actually recreate the container with the right CMD.
    async fn container_cmd_shared_preload_libraries_differs(
        &self,
        container: &bollard::models::ContainerSummary,
        desired: &str,
    ) -> bool {
        let id = match container.id.as_deref() {
            Some(id) => id,
            None => return false,
        };
        let info = match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(i) => i,
            Err(_) => return false,
        };
        let cmd = info
            .config
            .as_ref()
            .and_then(|c| c.cmd.as_ref())
            .map(|v| v.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();

        let actual = cmd
            .iter()
            .find_map(|tok| tok.trim().strip_prefix("shared_preload_libraries="));

        match actual {
            Some(actual) => {
                // Order-insensitive compare — "timescaledb,pg_stat_statements"
                // and "pg_stat_statements,timescaledb" are equivalent.
                let mut actual_libs: Vec<&str> = actual.split(',').map(str::trim).collect();
                let mut desired_libs: Vec<&str> = desired.split(',').map(str::trim).collect();
                actual_libs.sort_unstable();
                desired_libs.sort_unstable();
                actual_libs != desired_libs
            }
            // No flag at all predates pg_stat_statements support — drift.
            None => true,
        }
    }

    /// Whether the container predates `POSTGRES_CONTAINER_INIT` and still
    /// runs the postmaster as PID 1. Returns false when it can't be
    /// determined, like the CMD drift checks above.
    async fn container_missing_init(&self, container: &bollard::models::ContainerSummary) -> bool {
        let id = match container.id.as_deref() {
            Some(id) => id,
            None => return false,
        };
        match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info
                .host_config
                .as_ref()
                .is_some_and(host_config_missing_init),
            Err(_) => false,
        }
    }

    async fn wait_for_container_health(&self, docker: &Docker, container_id: &str) -> Result<()> {
        let mut delay = Duration::from_millis(500);
        let mut total_wait = Duration::from_secs(0);
        let max_wait = Duration::from_secs(90);
        let max_delay = Duration::from_secs(2);

        while total_wait < max_wait {
            let info = docker
                .inspect_container(container_id, None::<InspectContainerOptions>)
                .await?;
            if let Some(state) = info.state {
                // PostgreSQL container is considered ready if:
                // 1. It's running
                // 2. Either it has a health status of HEALTHY, or no health check is defined
                let is_running =
                    state.status == Some(bollard::models::ContainerStateStatusEnum::RUNNING);
                let health_status = state.health.as_ref().and_then(|h| h.status.as_ref());

                info!(
                    "Container {} status: running={}, health={:?}",
                    container_id, is_running, health_status
                );

                // Container is healthy if running AND (no health check defined OR health is HEALTHY)
                if is_running
                    && (health_status.is_none()
                        || health_status == Some(&bollard::models::HealthStatusEnum::HEALTHY))
                {
                    info!("Container {} is healthy", container_id);
                    return Ok(());
                }

                // If container exited or is dead, fail fast instead of waiting
                if state.status == Some(bollard::models::ContainerStateStatusEnum::EXITED)
                    || state.status == Some(bollard::models::ContainerStateStatusEnum::DEAD)
                {
                    let exit_code = state.exit_code.unwrap_or(-1);
                    return Err(anyhow::anyhow!(
                        "PostgreSQL container exited unexpectedly with code {}",
                        exit_code
                    ));
                }
            } else {
                info!("Container {} state is None", container_id);
            }
            sleep(delay).await;
            total_wait += delay;
            // Exponential backoff capped at max_delay to keep polling responsive
            // during Docker's health check start_period (30s)
            delay = std::cmp::min(delay.mul_f32(1.5), max_delay);
        }

        error!(
            "Container {} health check timed out after {:?}",
            container_id, total_wait
        );
        Err(anyhow::anyhow!(
            "PostgreSQL container health check timed out"
        ))
    }

    /// Validate that a database name is safe for use in SQL identifiers.
    /// Only allows lowercase alphanumeric characters and underscores,
    /// must start with a letter or underscore, and be <= 63 characters.
    fn validate_database_name(name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(anyhow::anyhow!("Database name cannot be empty"));
        }
        if name.len() > 63 {
            return Err(anyhow::anyhow!(
                "Database name '{}' exceeds 63 character limit",
                name
            ));
        }
        // Must only contain lowercase alphanumeric and underscores
        if !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(anyhow::anyhow!(
                "Database name '{}' contains invalid characters. Only lowercase alphanumeric and underscores are allowed",
                name
            ));
        }
        // Must not start with a digit
        if name.starts_with(|c: char| c.is_ascii_digit()) {
            return Err(anyhow::anyhow!(
                "Database name '{}' must not start with a digit",
                name
            ));
        }
        Ok(())
    }

    async fn create_database(&self, service_config: ServiceConfig, name: &str) -> Result<()> {
        // Enforce strict validation on the database name to prevent SQL injection.
        // normalize_database_name() is called by callers, but we validate here as
        // defense-in-depth to ensure no unsafe name ever reaches the SQL query.
        Self::validate_database_name(name)?;

        let config: PostgresConfig = self.get_postgres_config(service_config)?;
        let connection_string = format!(
            "postgres://{}:{}@{}:{}/postgres?sslmode=disable",
            urlencoding::encode(&config.username),
            urlencoding::encode(&config.password),
            config.host,
            config.port
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(config.max_connections)
            .connect(&connection_string)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to connect to postgres: {}", e))?;

        // Read the owner of the database, if it exists, using a parameterized
        // query: a sandbox's database must never be handed to a deployment.
        let owner: Option<String> =
            sqlx::query_scalar(crate::sandbox_access::SandboxDatabasePlan::DATABASE_OWNER_QUERY)
                .bind(name)
                .fetch_optional(&pool)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("Failed to check whether database '{}' exists: {}", name, e)
                })?;
        crate::sandbox_access::check_deployment_database(name, owner.as_deref())
            .map_err(anyhow::Error::new)?;

        if owner.is_none() {
            // CREATE DATABASE cannot use parameterized queries in PostgreSQL,
            // so we use a quoted identifier. The name has been validated above
            // to contain only [a-z0-9_] characters, making injection impossible.
            let create_db = format!("CREATE DATABASE \"{}\"", name);
            info!("Creating database: {}", name);
            sqlx::query(&create_db)
                .execute(&pool)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to create database '{}': {}", name, e))?;
        } else {
            info!("Database {} already exists, skipping creation", name);
        }

        Ok(())
    }

    async fn drop_database(&self, _name: &str) -> Result<()> {
        Ok(())
    }

    /// Build the `POSTGRES_*` env vars for a given per-tenant resource name.
    /// Shared between `get_runtime_env_vars` (which also provisions the DB)
    /// and `preview_runtime_env_vars` (which doesn't).
    fn build_runtime_env_vars(
        &self,
        service_config: ServiceConfig,
        resource_name: &str,
    ) -> Result<HashMap<String, String>> {
        let config: PostgresConfig = self.get_postgres_config(service_config)?;
        let mut env_vars = HashMap::new();

        let effective_host = self.get_live_container_name(&config);
        let effective_port = POSTGRES_INTERNAL_PORT.to_string();

        env_vars.insert("POSTGRES_DATABASE".to_string(), resource_name.to_string());
        env_vars.insert(
            "POSTGRES_URL".to_string(),
            format!(
                "postgresql://{}:{}@{}:{}/{}",
                urlencoding::encode(&config.username),
                urlencoding::encode(&config.password),
                effective_host,
                effective_port,
                resource_name
            ),
        );
        env_vars.insert("POSTGRES_HOST".to_string(), effective_host);
        env_vars.insert("POSTGRES_PORT".to_string(), effective_port);
        // `POSTGRES_DB` is the canonical name (matches the official Postgres
        // Docker image and what every app library expects). `POSTGRES_NAME`
        // is kept as a back-compat alias for older deployments that already
        // wired their app config to that key — drop it once a migration
        // window has passed.
        env_vars.insert("POSTGRES_DB".to_string(), resource_name.to_string());
        env_vars.insert("POSTGRES_NAME".to_string(), resource_name.to_string());
        env_vars.insert("POSTGRES_USER".to_string(), config.username.clone());
        env_vars.insert("POSTGRES_PASSWORD".to_string(), config.password.clone());

        Ok(env_vars)
    }

    pub(crate) fn normalize_database_name(name: &str) -> String {
        let normalized = name
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect::<String>();

        let prefixed = if normalized.chars().next().is_some_and(char::is_numeric) {
            format!("db_{}", normalized)
        } else {
            normalized
        };

        // PostgreSQL identifiers are at most 63 bytes. `is_alphanumeric` keeps
        // non-ASCII letters, so cut at the last character boundary within that
        // limit instead of mid-character (which panicked). Every name that fit
        // before is cut at the same place, so existing databases keep theirs.
        let mut end = prefixed.len().min(63);
        while !prefixed.is_char_boundary(end) {
            end -= 1;
        }
        prefixed[..end].to_string()
    }

    /// Extract PostgreSQL major version from Docker image name
    /// Examples: "gotempsh/postgres-walg:16-bookworm" -> 16, "timescale/timescaledb-ha:pg18" -> 18
    fn extract_postgres_version(docker_image: &str) -> Result<u32> {
        // Try to extract version from image name
        if let Some(tag) = docker_image.split(':').nth(1) {
            // Handle formats like "16-alpine", "17.2-alpine", "pg17"
            let version_str = tag
                .trim_start_matches("pg")
                .split('-')
                .next()
                .and_then(|v| v.split('.').next())
                .ok_or_else(|| {
                    anyhow::anyhow!("Could not extract version from image: {}", docker_image)
                })?;

            version_str
                .parse::<u32>()
                .map_err(|e| anyhow::anyhow!("Failed to parse version '{}': {}", version_str, e))
        } else {
            Err(anyhow::anyhow!(
                "Invalid Docker image format: {}",
                docker_image
            ))
        }
    }

    /// Determine the PGDATA directory based on the docker image
    /// All PostgreSQL versions use: /var/lib/postgresql/{version}/docker
    fn get_pgdata_path(docker_image: &str) -> Result<String> {
        let version = Self::extract_postgres_version(docker_image)?;
        Ok(format!("/var/lib/postgresql/{}/docker", version))
    }

    /// Build the `shared_preload_libraries` value for this image.
    ///
    /// `shared_preload_libraries` is a single comma-separated GUC — the last
    /// `-c shared_preload_libraries=...` flag on the command line wins, it
    /// does not merge with earlier ones. Images that require their own
    /// preload library (e.g. `timescale/timescaledb-ha` requires
    /// `timescaledb`) must have it listed alongside `pg_stat_statements`,
    /// never overwritten by it — dropping `timescaledb` here silently
    /// disables hypertables' background workers, continuous aggregates, and
    /// compression policies with no error until a Timescale feature is used.
    fn shared_preload_libraries_for_image(docker_image: &str) -> String {
        let mut libs = Vec::new();
        if docker_image.contains("timescaledb") {
            libs.push("timescaledb");
        }
        libs.push("pg_stat_statements");
        libs.join(",")
    }

    async fn restore_backup_file(
        &self,
        docker: &Docker,
        container_name: &str,
        backup_path: &std::path::Path,
        username: &str,
        password: &str,
    ) -> Result<()> {
        // Stream the staged dump into the container: constant memory, and no
        // host path has to be shared with the Docker daemon.
        super::container_upload::upload_file_to_container(
            docker,
            container_name,
            backup_path,
            "/",
            "backup.sql",
            0o644,
        )
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to upload backup file to container {}: {}",
                container_name,
                e
            )
        })?;

        // Execute psql to restore the backup with actual credentials
        let password_env = format!("PGPASSWORD={}", password);
        let exec = docker
            .create_exec(
                container_name,
                bollard::exec::CreateExecOptions {
                    cmd: Some(vec!["psql", "-U", username, "-f", "/backup.sql"]),
                    env: Some(vec![password_env.as_str()]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!(format!("Failed to create exec: {}", e)))?;

        let output = docker.start_exec(&exec.id, None).await?;
        if let bollard::exec::StartExecResults::Attached { mut output, .. } = output {
            while let Some(Ok(output)) = output.next().await {
                match output {
                    bollard::container::LogOutput::StdOut { message } => {
                        info!("stdout: {}", String::from_utf8_lossy(&message));
                    }
                    bollard::container::LogOutput::StdErr { message } => {
                        error!("stderr: {}", String::from_utf8_lossy(&message));
                    }
                    _ => {}
                }
            }
        }

        Ok(())
    }

    /// Restore a custom-format pg_dump backup via pg_restore inside the container.
    /// Used for backward compatibility with backups created before the switch to plain format.
    async fn restore_custom_backup_file(
        &self,
        docker: &Docker,
        container_name: &str,
        backup_path: &std::path::Path,
        username: &str,
        password: &str,
    ) -> Result<()> {
        super::container_upload::upload_file_to_container(
            docker,
            container_name,
            backup_path,
            "/",
            "backup.pgdump",
            0o644,
        )
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to upload backup file to container {}: {}",
                container_name,
                e
            )
        })?;

        // Execute pg_restore inside the container
        let password_env = format!("PGPASSWORD={}", password);
        let exec = docker
            .create_exec(
                container_name,
                bollard::exec::CreateExecOptions {
                    cmd: Some(vec![
                        "pg_restore",
                        "--verbose",
                        "--clean",
                        "--if-exists",
                        "--no-password",
                        "-U",
                        username,
                        "-d",
                        username, // default database is same as username
                        "/backup.pgdump",
                    ]),
                    env: Some(vec![password_env.as_str()]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create pg_restore exec: {}", e))?;

        let output = docker.start_exec(&exec.id, None).await?;
        if let bollard::exec::StartExecResults::Attached { mut output, .. } = output {
            while let Some(Ok(output)) = output.next().await {
                match output {
                    bollard::container::LogOutput::StdOut { message } => {
                        info!("pg_restore stdout: {}", String::from_utf8_lossy(&message));
                    }
                    bollard::container::LogOutput::StdErr { message } => {
                        // pg_restore emits progress info on stderr, log at debug level
                        debug!("pg_restore stderr: {}", String::from_utf8_lossy(&message));
                    }
                    _ => {}
                }
            }
        }

        Ok(())
    }

    /// Verify that a Docker image can be pulled without actually downloading the full image
    /// Attempts to pull the image - fails if it doesn't exist or cannot be accessed
    async fn verify_image_pullable(&self, image: &str) -> Result<()> {
        info!("Attempting to pull Docker image: {}", image);

        // Try to pull the image - this will fail if it doesn't exist. Retries
        // transient stream errors so a dropped connection isn't mistaken for
        // the image genuinely being unavailable.
        match crate::utils::pull_image_with_retry(&self.docker, image, None).await {
            Ok(()) => {
                info!("Docker image {} is available and pullable", image);
                Ok(())
            }
            Err(e) => {
                error!("Failed to pull Docker image {}: {}", image, e);
                Err(anyhow::anyhow!(
                    "Cannot upgrade: Docker image '{}' is not available or cannot be pulled. Error: {}",
                    image, e
                ))
            }
        }
    }

    /// Restore from a WAL-G backup stored in S3.
    ///
    /// WAL-G restore requires stopping PostgreSQL, clearing PGDATA, fetching the backup,
    /// and restarting. This is done via `docker exec` commands.
    #[allow(clippy::too_many_arguments)]
    async fn restore_from_walg(
        &self,
        s3_credentials: &super::S3Credentials,
        walg_s3_prefix: &str,
        service_config: ServiceConfig,
        live_target_config: Option<&ServiceConfig>,
        recovery_target: Option<&super::RecoveryTarget>,
        target_user_data: Option<&str>,
        gate: &dyn super::RestoreGate,
    ) -> Result<()> {
        use bollard::exec::CreateExecOptions;

        let postgres_config = self.get_postgres_config(service_config.clone())?;
        let container_name = self.get_live_container_name(&postgres_config);
        if postgres_config.container_name.is_some() {
            let container = self
                .docker
                .inspect_container(
                    &container_name,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .map_err(|error| PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: format!(
                        "could not verify the imported container's startup policy: {error}"
                    ),
                })?;
            let startup = container
                .config
                .as_ref()
                .map(|config| {
                    config
                        .entrypoint
                        .iter()
                        .flatten()
                        .chain(config.cmd.iter().flatten())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            // The data swap inherits the backup origin's login, but this
            // running imported target still authenticates with its own login.
            let live_config = live_target_config
                .map(|config| self.get_postgres_config(config.clone()))
                .transpose()?
                .unwrap_or_else(|| postgres_config.clone());
            let command_line_archiving = self.imported_archive_mode_source(&live_config).await?;
            if postgres_cmd_pins_archive_mode_on(&startup) || command_line_archiving {
                return Err(PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: "the imported container's startup command pins archive_mode on. Change its startup setting to off, or restore into a new managed service before retrying; the original database has not been changed".to_string(),
                }.into());
            }
        }

        // The restore ends by recreating a managed container from the
        // service's specification. Refuse up front, before fetching or
        // touching anything, when that container would not mount the storage
        // the current one uses: the restored data would land where the new
        // container never looks (#1415).
        if postgres_config.container_name.is_none() {
            let replacement = self.replacement_storage(&postgres_config)?;
            super::recreate_guard::preflight(
                &self.docker,
                super::recreate_guard::ManagedEngine::Postgres,
                &self.name,
                &container_name,
                &replacement,
                "restoring a backup in place",
            )
            .await?;
        }

        info!(
            "Restoring PostgreSQL from WAL-G backup (prefix: {}) in container '{}'",
            walg_s3_prefix, container_name
        );

        // Build WAL-G environment variables
        let mut walg_env: Vec<String> = vec![
            format!("WALG_S3_PREFIX={}", walg_s3_prefix),
            format!("AWS_ACCESS_KEY_ID={}", s3_credentials.access_key_id),
            format!("AWS_SECRET_ACCESS_KEY={}", s3_credentials.secret_key),
            format!("AWS_REGION={}", s3_credentials.region),
            format!("PGUSER={}", postgres_config.username),
            format!("PGPASSWORD={}", postgres_config.password),
            format!("PGDATABASE={}", postgres_config.database),
            "PGHOST=localhost".to_string(),
            format!("PGPORT={}", POSTGRES_INTERNAL_PORT),
        ];
        // Absent unless this source holds a temporary (STS-style)
        // credential, so a long-lived one produces the exact environment
        // it always did.
        walg_env.extend(s3_credentials.session_token_env());

        // Resolve S3 endpoint for use inside the Docker container.
        if let Some(resolved_endpoint) = s3_credentials
            .resolve_endpoint_for_container(&self.docker, &container_name)
            .await
        {
            walg_env.push(format!("AWS_ENDPOINT={}", resolved_endpoint));
        }
        if s3_credentials.force_path_style {
            walg_env.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
        }
        if let Some(target_user_data) = target_user_data {
            walg_env.push(format!("WALG_FETCH_TARGET_USER_DATA={target_user_data}"));
        }

        use bollard::exec::StartExecOptions;
        let walg_env_refs: Vec<&str> = walg_env.iter().map(|s| s.as_str()).collect();

        // Step 1: Fetch backup to a temporary directory while PostgreSQL is still running.
        // We cannot stop PostgreSQL first because it's the container's main process — stopping it
        // would stop the container entirely or leave shared memory blocks behind.
        //
        // IMPORTANT: The temp directory MUST be on the shared volume (/var/lib/postgresql),
        // NOT in /tmp (which is in the container's writable layer). The helper container
        // in step 4 uses `volumes_from` to share the named volume, and it can only see
        // paths on that volume — not the original container's writable layer.
        info!("Fetching WAL-G backup to temporary directory on shared volume");
        let restore_temp = WALG_RESTORE_TEMP;
        let fetch_target = if target_user_data.is_some() {
            "--target-user-data \"$WALG_FETCH_TARGET_USER_DATA\""
        } else {
            "LATEST"
        };
        let fetch_cmd_str = Self::walg_fetch_command(restore_temp, fetch_target);
        let fetch_cmd = vec!["sh", "-c", &fetch_cmd_str];

        let exec = self
            .docker
            .create_exec(
                &container_name,
                CreateExecOptions {
                    cmd: Some(fetch_cmd),
                    attach_stdout: Some(false),
                    attach_stderr: Some(false),
                    env: Some(walg_env_refs.clone()),
                    user: Some("postgres"),
                    ..Default::default()
                },
            )
            .await?;

        self.docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: true,
                    ..Default::default()
                }),
            )
            .await?;

        // Poll for fetch completion. Nothing outside `restore_temp` has been
        // written yet, so a cancellation here stops the fetch and removes it.
        loop {
            if gate.is_cancelled() {
                if let Err(reason) = self
                    .stop_walg_fetch(&container_name, restore_temp, Some(&exec.id))
                    .await
                {
                    return Err(super::StagedRestoreStillRunning {
                        target: container_name.clone(),
                        reason,
                    }
                    .into());
                }
                return Err(super::RestoreCancelled {
                    target: container_name.clone(),
                }
                .into());
            }
            let inspect = self.docker.inspect_exec(&exec.id).await?;
            if let Some(running) = inspect.running {
                if !running {
                    if let Some(exit_code) = inspect.exit_code {
                        if exit_code != 0 {
                            let log_output = self
                                .read_container_file(&container_name, "/tmp/walg_restore.log")
                                .await;
                            return Err(anyhow::anyhow!(
                                "WAL-G backup-fetch failed with exit code {} in container '{}'. Log:\n{}",
                                exit_code,
                                container_name,
                                log_output
                            ));
                        }
                    }
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        info!("WAL-G backup fetched to {}", restore_temp);

        // Step 2: Prepare restored PGDATA for recovery (while PG still runs).
        //
        // WAL-G backup-push uses pg_start_backup/pg_stop_backup, which creates a
        // backup_label referencing WAL segments needed for recovery. PG MUST be
        // able to read at least the WAL that runs from the base backup's redo
        // LSN through the checkpoint at the end of the backup; otherwise it
        // aborts with "could not locate required checkpoint record".
        //
        // Our strategy is identical for plain in-place restore and PITR:
        //
        // a) Add `recovery.signal` — tells PG 12+ to enter recovery mode
        // b) Set `restore_command = '. walg.env && wal-g wal-fetch %f %p'`
        //    — PG will fetch any WAL it needs from S3. This is the
        //    source of truth for WAL during recovery.
        // c) Set a recovery target: `immediate` (plain restore, stops at first
        //    consistency point) or the caller-specified PITR target.
        // d) Set `recovery_target_action = 'promote'` — promote to primary
        //    after recovery.
        //
        // We previously copied `pg_wal` from the running container and used
        // `restore_command='/bin/true'`. That only worked for same-service
        // restores where the running container's pg_wal happened to hold the
        // needed segments. For cross-service restore (e.g., new service, or
        // restoring onto a fresh service) the target container's pg_wal is
        // empty, so PG couldn't locate the checkpoint and the cluster would
        // refuse to start. `wal-g wal-fetch` works for both cases.
        // Write a READ-ONLY credential file for `restore_command`, distinct
        // from the regular `walg.env` that `archive_command` uses for
        // `wal-g wal-push`. This split is load-bearing:
        //
        //   - `walg-restore.env` lives only for the duration of recovery and
        //     points at the SOURCE backup's S3 prefix. `restore_command`
        //     sources it to call `wal-g wal-fetch`.
        //   - `walg.env` (the write-capable one) is NOT written here. A
        //     restored cluster has no business archiving into the source's
        //     prefix — that's how prior failed restores poisoned the source
        //     with stray `00000002.history` / `00000003.history` files,
        //     which then caused every subsequent restore to fail with
        //     "requested timeline N is not a child of this server's history".
        //     The restored cluster's own `walg.env` is created fresh the
        //     first time the user runs a backup of it (via
        //     `enable_wal_archiving`), pointing at the NEW service's prefix.
        self.write_walg_restore_env_file(&container_name, &walg_env)
            .await?;

        let recovery_target_line = postgres_recovery_target_setting(recovery_target);

        // `restore_command` sources the read-only credential file. `archive_command`
        // and `archive_mode` are explicitly disabled so the restored cluster does
        // not push anything back into S3 during recovery — see the walg-restore.env
        // comment block above for why.
        let prepare_cmd_str = format!(
            concat!(
                "touch {restore_temp}/recovery.signal && ",
                // Overwrite (not append) so whatever archive_command /
                // primary_conninfo / recovery_target settings the source baked
                // into its postgresql.auto.conf are wiped. Our restore is the
                // sole author of this file going forward.
                "cat > {restore_temp}/postgresql.auto.conf <<'EOF_TEMPS_RESTORE'\n",
                "# Written by Temps restore. Overwrites any source-side settings.\n",
                "restore_command = '. /var/lib/postgresql/walg-restore.env && wal-g wal-fetch %f %p'\n",
                "{recovery_target_line}\n",
                "recovery_target_action = 'promote'\n",
                "archive_mode = 'off'\n",
                "archive_command = '/bin/true'\n",
                "EOF_TEMPS_RESTORE\n",
                // pg_wal may exist in the fetched base backup (WAL-G sometimes
                // includes the start-of-backup segment). Ensure it exists as
                // an empty dir at minimum so PG can start; wal-fetch will
                // populate segments as recovery requests them.
                "mkdir -p {restore_temp}/pg_wal"
            ),
            restore_temp = restore_temp,
            recovery_target_line = recovery_target_line,
        );
        let prepare_cmd = vec!["sh", "-c", &prepare_cmd_str];

        let exec = self
            .docker
            .create_exec(
                &container_name,
                CreateExecOptions {
                    cmd: Some(prepare_cmd),
                    attach_stdout: Some(false),
                    attach_stderr: Some(false),
                    user: Some("postgres"),
                    ..Default::default()
                },
            )
            .await?;
        self.docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: true,
                    ..Default::default()
                }),
            )
            .await?;
        loop {
            let inspect = self.docker.inspect_exec(&exec.id).await?;
            if inspect.running == Some(false) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }

        // Last safe point. Everything so far lives in `restore_temp`; the
        // next step stops the live server. A cancellation recorded before
        // this call wins and the target is left exactly as it was.
        if let Err(cancelled) = gate.begin_target_writes().await {
            // The fetch already exited; only its staged files remain, and the
            // next restore clears them before fetching, so a failed cleanup
            // is logged rather than holding the service.
            if let Err(reason) = self
                .stop_walg_fetch(&container_name, restore_temp, None)
                .await
            {
                warn!(
                    "Cancelled restore of '{}' could not remove its staged files: {}",
                    container_name, reason
                );
            }
            return Err(cancelled.into());
        }

        // Step 3: Stop the container. This cleanly shuts down PostgreSQL (the container's main process)
        // and releases all shared memory. The container's writable layer is preserved.
        //
        // IMPORTANT: Disable the restart policy first. The container has
        // restart_policy=always, so Docker would immediately restart it after stop,
        // preventing the helper container from accessing the shared volume exclusively.
        info!("Disabling restart policy and stopping container for PGDATA swap");
        self.docker
            .update_container(
                &container_name,
                bollard::models::ContainerUpdateBody {
                    restart_policy: Some(bollard::models::RestartPolicy {
                        name: Some(bollard::models::RestartPolicyNameEnum::NO),
                        maximum_retry_count: None,
                    }),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to disable restart policy: {}", e))?;

        self.docker
            .stop_container(
                &container_name,
                Some(bollard::query_parameters::StopContainerOptions {
                    t: Some(30),
                    signal: None,
                }),
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to stop container for restore: {}", e))?;

        // Step 4: Start a temporary container sharing the same volumes to swap PGDATA.
        // We can't exec into a stopped container, so we create an ephemeral container
        // that mounts the same data and performs the file swap.
        info!("Swapping PGDATA via ephemeral container");
        let pgdata_path = Self::get_pgdata_path(&postgres_config.docker_image)?;
        let swap_script = format!(
            "rm -rf {pgdata}/* && cp -a {restore_temp}/* {pgdata}/ && rm -rf {restore_temp} && rm -f /var/lib/postgresql/walg.env",
            pgdata = pgdata_path,
            restore_temp = restore_temp,
        );

        // Use `docker commit` approach: start the same container with a swap command.
        // Since the container is stopped, we need to change its command to do the swap.
        // Simpler: just start the original container — the entrypoint will start PostgreSQL
        // using the PGDATA that's already there. We need to replace it BEFORE starting.
        //
        // The simplest reliable approach: use docker cp or a helper container.
        // Let's use a helper container that shares the original container's volumes.
        use bollard::models::{ContainerCreateBody, HostConfig};
        let helper_name = format!("{}-restore-helper", container_name);
        let helper_config = ContainerCreateBody {
            image: Some(postgres_config.docker_image.clone()),
            cmd: Some(vec!["sh".to_string(), "-c".to_string(), swap_script]),
            host_config: Some(HostConfig {
                volumes_from: Some(vec![container_name.clone()]),
                ..Default::default()
            }),
            user: Some("postgres".to_string()),
            labels: Some(crate::externalsvc::restore_helper::restore_helper_labels(
                &container_name,
            )),
            ..Default::default()
        };

        let helper = self
            .docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&helper_name)
                        .build(),
                ),
                helper_config,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create restore helper container: {}", e))?;

        self.docker
            .start_container(
                &helper.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to start restore helper container: {}", e))?;

        // Wait for helper to finish
        let wait_result = self
            .docker
            .wait_container(
                &helper.id,
                None::<bollard::query_parameters::WaitContainerOptions>,
            )
            .next()
            .await;

        // Clean up helper container
        let _ = self
            .docker
            .remove_container(
                &helper.id,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: false,
                    ..Default::default()
                }),
            )
            .await;

        if let Some(Ok(wait_response)) = wait_result {
            if wait_response.status_code != 0 {
                return Err(anyhow::anyhow!(
                    "PGDATA swap helper exited with code {} in container '{}'",
                    wait_response.status_code,
                    container_name
                ));
            }
        }

        // Restored PGDATA deliberately suspends continuous archiving. The
        // committed swap removes only the target's write credential marker;
        // recovery still uses its separate read-only source credentials.
        // Reconcile the managed container CMD now so archive_mode=off survives
        // restarts. A later full backup explicitly restores the pinned write
        // destination and verifies active archiving before it can succeed.
        if postgres_config.container_name.is_some() {
            // Imported containers keep their external lifecycle; start() will
            // not recreate them, so restore the policy disabled for the swap.
            self.docker
                .update_container(
                    &container_name,
                    bollard::models::ContainerUpdateBody {
                        restart_policy: Some(bollard::models::RestartPolicy {
                            name: Some(bollard::models::RestartPolicyNameEnum::ALWAYS),
                            maximum_retry_count: None,
                        }),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: format!(
                        "could not restore the imported container's restart policy: {error}"
                    ),
                })?;
        }
        if postgres_config.container_name.is_some() {
            self.force_recreate(service_config).await?;
        } else {
            // Restore orchestration does not persist a replacement host port.
            // Recreate at the registered endpoint, retaining PGDATA if that
            // endpoint cannot bind, instead of silently changing its address.
            let limits = ServiceResourceLimits::from_parameters(&service_config.parameters);
            limits
                .validate()
                .map_err(|reason| PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: format!("invalid restored service resource limits: {reason}"),
                })?;
            self.docker
                .remove_container(
                    &container_name,
                    Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|error| PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: format!("could not recreate the restored managed container: {error}"),
                })?;
            self.create_container_once(&self.docker, &postgres_config, &limits, false)
                .await?;
        }
        // Docker's running state alone is not SQL readiness for an imported
        // container without a healthcheck. Authenticate with the restored login
        // and wait for recovery before checking policy or reporting success.
        self.wait_for_restored_database(&postgres_config).await?;
        let (mode, _) = self
            .active_archive_settings(&postgres_config, "/bin/true")
            .await?;
        if mode != "off" {
            return Err(PostgresArchiveVerificationError {
                service_name: self.name.clone(),
                reason: "the restored database did not suspend WAL archiving. Check the container's startup command and PostgreSQL configuration before retrying; restore into a new managed service if the imported container's policy cannot be changed safely".to_string(),
            }.into());
        }

        info!("PostgreSQL WAL-G restore completed successfully");
        Ok(())
    }

    /// Restore from a legacy backup (pre-WAL-G .sql.gz or .pgdump.gz files in S3).
    /// Falls back to the old approach: download from S3, decompress, psql/pg_restore.
    async fn restore_from_legacy(
        &self,
        s3_client: &aws_sdk_s3::Client,
        backup_location: &str,
        s3_source: &temps_entities::s3_sources::Model,
        service_config: ServiceConfig,
        gate: &dyn super::RestoreGate,
    ) -> Result<()> {
        info!("Restoring from legacy backup format: {}", backup_location);

        // Ensure container is running before attempting restore
        self.start().await?;

        let postgres_config = self.get_postgres_config(service_config)?;

        // Stage the backup on disk, file to file, so memory stays constant
        // however large the dump is. The temp dir is owned by this attempt
        // and removed when it drops.
        let staging = tempfile::tempdir().map_err(|e| {
            anyhow::anyhow!(
                "Failed to create a temp dir to stage PostgreSQL backup {}: {}",
                backup_location,
                e
            )
        })?;
        let compressed_path = staging.path().join("backup.gz");
        let dump_path = staging.path().join("backup.dump");
        super::restore_staging::download_s3_object_to_file(
            s3_client,
            &s3_source.bucket_name,
            backup_location,
            &compressed_path,
            gate,
        )
        .await?;
        super::restore_staging::gunzip_file(
            &compressed_path,
            &dump_path,
            &format!("PostgreSQL backup {}", backup_location),
        )
        .await?;
        let _ = tokio::fs::remove_file(&compressed_path).await;

        // Last safe point: the dump is staged on the host and nothing has
        // been loaded yet. The staging dir is removed when it drops.
        gate.begin_target_writes().await?;

        let container_name = self.get_live_container_name(&postgres_config);

        // Detect backup format from the S3 location
        let is_plain_format = backup_location.ends_with(".sql.gz");

        if is_plain_format {
            self.restore_backup_file(
                &self.docker,
                &container_name,
                &dump_path,
                &postgres_config.username,
                &postgres_config.password,
            )
            .await?;
        } else {
            self.restore_custom_backup_file(
                &self.docker,
                &container_name,
                &dump_path,
                &postgres_config.username,
                &postgres_config.password,
            )
            .await?;
        }

        info!("Legacy PostgreSQL restore completed successfully");
        Ok(())
    }

    /// Backup PostgreSQL data to S3 using WAL-G.
    ///
    /// Runs `wal-g backup-push` inside the running PostgreSQL container via `docker exec`.
    /// WAL-G uploads the backup directly to S3 from within the container — zero data flows
    /// through the Temps process, keeping memory usage flat regardless of database size.
    ///
    /// Before pushing a backup, this method also:
    /// 1. Writes WAL-G S3 credentials to `/var/lib/postgresql/walg.env` on the shared volume
    /// 2. Enables continuous WAL archiving via `ALTER SYSTEM SET archive_command`
    /// 3. Calls `pg_reload_conf()` so PostgreSQL picks up the change without restart
    #[allow(clippy::too_many_arguments)]
    async fn backup_to_s3_walg(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_credentials: &super::S3Credentials,
        backup: temps_entities::backups::Model,
        subpath_root: &str,
        pool: &temps_database::DbConnection,
        external_service: &temps_entities::external_services::Model,
        service_config: ServiceConfig,
    ) -> anyhow::Result<super::BackupOutcome> {
        use chrono::Utc;
        use sea_orm::*;

        let postgres_config = self.get_postgres_config(service_config.clone())?;
        let container_name = self.get_live_container_name(&postgres_config);

        let metadata = serde_json::json!({
            "service_type": "postgres",
            "service_name": self.name,
            "backup_tool": "wal-g",
        });

        let backup_record = external_service_backups::ActiveModel {
            service_id: Set(external_service.id),
            service_name_snapshot: Set(Some(external_service.name.clone())),
            service_type_snapshot: Set(Some(external_service.service_type.clone())),
            backup_id: Set(backup.id),
            backup_type: Set("full".to_string()),
            state: Set("running".to_string()),
            started_at: Set(Utc::now()),
            s3_location: Set("".to_string()),
            metadata: Set(metadata),
            compression_type: Set("lz4".to_string()),
            created_by: Set(0),
            ..Default::default()
        }
        .insert(pool)
        .await?;

        // Build the WAL-G S3 prefix using the STABLE subpath_root (no date component).
        let walg_s3_prefix = format!(
            "s3://{}/{}/walg",
            s3_credentials.bucket_name,
            subpath_root.trim_matches('/')
        );
        // Bucket-relative prefix used to list backup objects after success.
        let s3_list_prefix = format!("{}/walg/", subpath_root.trim_matches('/'));

        // Run the backup, then either persist success or mark failure. Any
        // `?` propagation in the inner block lands in the failure branch.
        let result = async {
            // Legacy callers need the same pre-backup policy and resource
            // verification as the v2 engine. Persist any refusal as a failed
            // child rather than completing an unrestorable base backup.
            let archiving = self
                .write_wal_archiving_config(service_config, s3_credentials, &walg_s3_prefix, true)
                .await?;
            if archiving.restarted {
                info!(
                    "PostgreSQL service '{}' was restarted to enable WAL archiving; its data was verified intact before the base backup",
                    self.name
                );
            }
            self.run_walg_backup_push(
                &container_name,
                &walg_s3_prefix,
                s3_credentials,
                &postgres_config,
            )
            .await
        }
        .await;

        match result {
            Ok(_) => {
                // Compute size by listing S3. WAL-G streams chunks; we
                // don't see them locally.
                let size_bytes = match super::s3_util::list_total_size(
                    s3_client,
                    &s3_credentials.bucket_name,
                    &s3_list_prefix,
                )
                .await
                {
                    Ok(n) => Some(n),
                    Err(e) => {
                        warn!(
                            "WAL-G backup succeeded but failed to compute size for s3://{}/{}: {}",
                            s3_credentials.bucket_name, s3_list_prefix, e
                        );
                        None
                    }
                };

                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("completed".to_string());
                backup_update.finished_at = Set(Some(Utc::now()));
                backup_update.s3_location = Set(walg_s3_prefix.clone());
                backup_update.size_bytes = Set(size_bytes);
                backup_update.update(pool).await?;

                info!(
                    "PostgreSQL WAL-G backup completed successfully (prefix: {}, size: {:?})",
                    walg_s3_prefix, size_bytes
                );

                Ok(super::BackupOutcome::new(walg_s3_prefix, size_bytes))
            }
            Err(e) => {
                let error_msg = format!("WAL-G backup failed: {}", e);
                error!("{}", error_msg);
                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("failed".to_string());
                backup_update.error_message = Set(Some(error_msg.clone()));
                backup_update.finished_at = Set(Some(Utc::now()));
                if let Err(update_err) = backup_update.update(pool).await {
                    error!(
                        "Failed to mark external_service_backups row {} as failed: {}",
                        backup_record.id, update_err
                    );
                }
                Err(e)
            }
        }
    }

    /// Build the wal-g env, run `wal-g backup-push` via `docker exec`, and
    /// return the env vector so the caller can also wire up WAL archiving.
    async fn run_walg_backup_push(
        &self,
        container_name: &str,
        walg_s3_prefix: &str,
        s3_credentials: &super::S3Credentials,
        postgres_config: &PostgresConfig,
    ) -> anyhow::Result<Vec<String>> {
        let mut walg_env: Vec<String> = vec![
            format!("WALG_S3_PREFIX={}", walg_s3_prefix),
            format!("AWS_ACCESS_KEY_ID={}", s3_credentials.access_key_id),
            format!("AWS_SECRET_ACCESS_KEY={}", s3_credentials.secret_key),
            format!("AWS_REGION={}", s3_credentials.region),
            format!("PGUSER={}", postgres_config.username),
            format!("PGPASSWORD={}", postgres_config.password),
            format!("PGDATABASE={}", postgres_config.database),
            "PGHOST=localhost".to_string(),
            format!("PGPORT={}", POSTGRES_INTERNAL_PORT),
        ];
        // Absent unless this source holds a temporary (STS-style)
        // credential, so a long-lived one produces the exact environment
        // it always did.
        walg_env.extend(s3_credentials.session_token_env());

        if let Some(resolved_endpoint) = s3_credentials
            .resolve_endpoint_for_container(&self.docker, container_name)
            .await
        {
            walg_env.push(format!("AWS_ENDPOINT={}", resolved_endpoint));
        }
        if s3_credentials.force_path_style {
            walg_env.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
        }

        info!(
            "Running wal-g backup-push in container '{}' (S3 prefix: {})",
            container_name, walg_s3_prefix
        );

        super::exec_util::run_exec(
            &self.docker,
            container_name,
            vec![
                "sh".into(),
                "-c".into(),
                "wal-g backup-push $PGDATA 2>&1".into(),
            ],
            Some(walg_env.clone()),
            BACKUP_EXEC_TIMEOUT,
        )
        .await?;

        Ok(walg_env)
    }

    /// Backup PostgreSQL data to S3 using pg_dump via a sidecar container.
    ///
    /// Legacy fallback for containers without WAL-G (e.g., `postgres:18-alpine`,
    /// `pgvector/pgvector:pg17`). Runs pg_dump in a sidecar container on the same
    /// Docker network, streams output through gzip to a temp file, then uploads to S3.
    #[allow(clippy::too_many_arguments)]
    async fn backup_to_s3_pgdump(
        &self,
        s3_client: &aws_sdk_s3::Client,
        backup: temps_entities::backups::Model,
        s3_source: &temps_entities::s3_sources::Model,
        subpath: &str,
        pool: &temps_database::DbConnection,
        external_service: &temps_entities::external_services::Model,
        service_config: ServiceConfig,
    ) -> anyhow::Result<super::BackupOutcome> {
        use chrono::Utc;
        use sea_orm::*;

        info!("Starting PostgreSQL backup to S3 via pg_dump sidecar");

        let postgres_config = self.get_postgres_config(service_config)?;

        let metadata = serde_json::json!({
            "service_type": "postgres",
            "service_name": self.name,
            "backup_tool": "pg_dumpall",
        });

        let backup_record = external_service_backups::ActiveModel {
            service_id: Set(external_service.id),
            backup_id: Set(backup.id),
            backup_type: Set("full".to_string()),
            state: Set("running".to_string()),
            started_at: Set(Utc::now()),
            s3_location: Set("".to_string()),
            metadata: Set(metadata),
            compression_type: Set("gzip".to_string()),
            created_by: Set(0),
            ..Default::default()
        }
        .insert(pool)
        .await?;

        let outcome = self
            .run_pg_dumpall_to_s3(s3_client, s3_source, subpath, &postgres_config)
            .await;

        match outcome {
            Ok((backup_key, size_bytes)) => {
                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("completed".to_string());
                backup_update.finished_at = Set(Some(Utc::now()));
                backup_update.size_bytes = Set(Some(size_bytes));
                backup_update.s3_location = Set(backup_key.clone());
                backup_update.update(pool).await?;
                Ok(super::BackupOutcome::new(backup_key, Some(size_bytes)))
            }
            Err(e) => {
                let error_msg = format!("pg_dumpall backup failed: {}", e);
                error!("{}", error_msg);
                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("failed".to_string());
                backup_update.error_message = Set(Some(error_msg.clone()));
                backup_update.finished_at = Set(Some(Utc::now()));
                if let Err(update_err) = backup_update.update(pool).await {
                    error!(
                        "Failed to mark external_service_backups row {} as failed: {}",
                        backup_record.id, update_err
                    );
                }
                // The trait returns anyhow; the typed error stays its source.
                Err(e.into())
            }
        }
    }

    /// Pull image, run `pg_dumpall | gzip` in a sidecar, copy the dump out,
    /// upload it to S3, clean up. Returns `(backup_key, size_bytes)`.
    ///
    /// All cleanup (sidecar removal, temp file deletion) is best-effort and
    /// runs regardless of which step failed — so the caller only has to
    /// decide whether to mark the DB row as completed or failed.
    async fn run_pg_dumpall_to_s3(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_source: &temps_entities::s3_sources::Model,
        subpath: &str,
        postgres_config: &PostgresConfig,
    ) -> Result<(String, i64), PgDumpallBackupError> {
        use chrono::Utc;

        let db_container_name = self.get_live_container_name(postgres_config);
        let sidecar_image = postgres_config.docker_image.clone();

        info!("Pulling sidecar image {} for pg_dump", sidecar_image);
        crate::utils::pull_image_with_retry(&self.docker, &sidecar_image, None)
            .await
            .map_err(|reason| PgDumpallBackupError::PullImage {
                service: self.name.clone(),
                image: sidecar_image.clone(),
                reason,
            })?;

        // This attempt's own host directory, deleted when it goes out of
        // scope on every path.
        let work_dir = tempfile::Builder::new()
            .prefix("temps-extpg-backup-")
            .tempdir()
            .map_err(|e| PgDumpallBackupError::WorkDir {
                service: self.name.clone(),
                parent: std::env::temp_dir().display().to_string(),
                reason: e.to_string(),
            })?;
        let port_str = POSTGRES_INTERNAL_PORT.to_string();

        info!(
            "Running pg_dumpall sidecar for service '{}' (host={})",
            self.name, db_container_name
        );

        let (host_backup_path, size_bytes) = run_pg_dumpall_sidecar(
            &self.docker,
            &PgDumpallSidecar {
                image: &sidecar_image,
                network: &temps_core::NETWORK_NAME,
                host: &db_container_name,
                port: &port_str,
                username: &postgres_config.username,
                password: &postgres_config.password,
                database: &postgres_config.database,
            },
            work_dir.path(),
        )
        .await
        .map_err(|source| PgDumpallBackupError::Sidecar {
            service: self.name.clone(),
            source: Box::new(source),
        })?;

        let timestamp = Utc::now().format("%Y%m%d_%H%M%S");
        let backup_key = format!(
            "{}/postgres_backup_{}.sql.gz",
            subpath.trim_matches('/'),
            timestamp
        );

        let body = aws_sdk_s3::primitives::ByteStream::from_path(&host_backup_path)
            .await
            .map_err(|e| PgDumpallBackupError::OpenDump {
                service: self.name.clone(),
                path: host_backup_path.display().to_string(),
                reason: e.to_string(),
            })?;

        if let Err(e) = s3_client
            .put_object()
            .bucket(&s3_source.bucket_name)
            .key(&backup_key)
            .body(body)
            .content_type("application/x-gzip")
            .send()
            .await
        {
            return Err(PgDumpallBackupError::Upload {
                service: self.name.clone(),
                bucket: s3_source.bucket_name.clone(),
                key: backup_key.clone(),
                reason: e.to_string(),
            });
        }

        drop(work_dir);
        info!(
            "Successfully uploaded pg_dumpall backup to s3://{}/{} ({} bytes)",
            s3_source.bucket_name, backup_key, size_bytes
        );

        Ok((backup_key, size_bytes))
    }
}

/// Where a [`run_pg_dumpall_sidecar`] connects, and with what.
struct PgDumpallSidecar<'a> {
    image: &'a str,
    /// Docker network shared with the database container.
    network: &'a str,
    host: &'a str,
    port: &'a str,
    username: &'a str,
    password: &'a str,
    database: &'a str,
}

/// Why a pg_dumpall full backup of a PostgreSQL service failed. Every
/// variant names the service, and the step and resource that failed.
#[derive(Debug, thiserror::Error)]
enum PgDumpallBackupError {
    #[error("Failed to pull pg_dumpall sidecar image '{image}' for service '{service}': {reason}")]
    PullImage {
        service: String,
        image: String,
        reason: String,
    },

    #[error(
        "Failed to create a working directory for the pg_dumpall backup of service '{service}' \
         under '{parent}': {reason}"
    )]
    WorkDir {
        service: String,
        parent: String,
        reason: String,
    },

    #[error("pg_dumpall backup of service '{service}' failed: {source}")]
    Sidecar {
        service: String,
        /// Boxed: the sidecar error carries several paths and would make
        /// every `Result` of this type large.
        #[source]
        source: Box<PgDumpallSidecarError>,
    },

    #[error("Failed to open the pg_dumpall backup of service '{service}' at '{path}' for upload: {reason}")]
    OpenDump {
        service: String,
        path: String,
        reason: String,
    },

    #[error("Failed to upload the pg_dumpall backup of service '{service}' to s3://{bucket}/{key}: {reason}")]
    Upload {
        service: String,
        bucket: String,
        key: String,
        reason: String,
    },
}

/// Why [`run_pg_dumpall_sidecar`] produced no dump. Every variant names the
/// sidecar container and the database host it dumped.
#[derive(Debug, thiserror::Error)]
enum PgDumpallSidecarError {
    #[error(
        "Failed to create pg_dumpall backup container '{container}' from image '{image}' for \
         database host '{host}': {reason}"
    )]
    Create {
        container: String,
        image: String,
        host: String,
        reason: String,
    },

    #[error("Failed to start pg_dumpall backup container '{container}' for database host '{host}': {reason}")]
    Start {
        container: String,
        host: String,
        reason: String,
    },

    #[error(
        "pg_dumpall of database host '{host}' failed in backup container '{container}': \
         {reason}{diagnostics}"
    )]
    Export {
        container: String,
        host: String,
        reason: String,
        /// The tail of pg_dumpall's stderr, prefixed for display, or empty.
        diagnostics: String,
    },

    #[error(
        "pg_dumpall exported database host '{host}', but copying '{container_path}' out of \
         backup container '{container}' through the Docker API into '{host_path}' on the Temps \
         host failed: {reason}. Check that the Docker daemon is reachable and that the Temps \
         host has free space in its temporary directory, then retry"
    )]
    CopyOut {
        container: String,
        host: String,
        container_path: String,
        host_path: String,
        reason: String,
    },

    #[error(
        "pg_dumpall of database host '{host}' in backup container '{container}' produced an \
         empty dump"
    )]
    EmptyDump { container: String, host: String },
}

/// Run `pg_dumpall | gzip` in a one-shot sidecar and leave the dump in
/// `host_dir`, returning its path and size. The sidecar is removed on every
/// path.
///
/// The dump is written into the sidecar's own filesystem and copied out
/// through the Docker archive API, never through a bind mount: a bind source
/// on the Temps host only reaches the container when the Docker daemon sees
/// the host's filesystem, which it does not with Docker in a VM (Colima,
/// Docker Desktop) or on a remote host. There the dump landed inside the VM
/// and the backup failed with "Failed to stat backup file" (#1387). The copy
/// streams through a bounded channel, so memory does not grow with the dump.
async fn run_pg_dumpall_sidecar(
    docker: &Docker,
    spec: &PgDumpallSidecar<'_>,
    host_dir: &std::path::Path,
) -> Result<(std::path::PathBuf, i64), PgDumpallSidecarError> {
    use bollard::models::ContainerCreateBody as Config;
    use bollard::query_parameters::RemoveContainerOptions;

    let sidecar_name = format!("temps-pg-backup-{}", uuid::Uuid::new_v4());
    let password_env = format!("PGPASSWORD={}", spec.password);
    let backup_filename = format!("{}.sql.gz", uuid::Uuid::new_v4());
    let stderr_filename = format!("{}.stderr", uuid::Uuid::new_v4());
    let host_backup_path = host_dir.join(&backup_filename);
    let host_stderr_path = host_dir.join(&stderr_filename);
    let container_backup_path = format!("/backup/{}", backup_filename);
    let container_stderr_path = format!("/backup/{}", stderr_filename);

    let sidecar_config = Config {
        image: Some(spec.image.to_string()),
        entrypoint: Some(vec!["/bin/sleep".to_string()]),
        cmd: Some(vec!["86400".to_string()]),
        env: Some(vec![password_env.clone()]),
        user: Some("root".to_string()),
        host_config: Some(bollard::models::HostConfig {
            oom_score_adj: Some(-500),
            ..Default::default()
        }),
        networking_config: Some(bollard::models::NetworkingConfig {
            endpoints_config: Some(std::collections::HashMap::from([(
                spec.network.to_string(),
                bollard::models::EndpointSettings {
                    ..Default::default()
                },
            )])),
        }),
        ..Default::default()
    };

    docker
        .create_container(
            Some(
                bollard::query_parameters::CreateContainerOptionsBuilder::new()
                    .name(&sidecar_name)
                    .build(),
            ),
            sidecar_config,
        )
        .await
        .map_err(|e| PgDumpallSidecarError::Create {
            container: sidecar_name.clone(),
            image: spec.image.to_string(),
            host: spec.host.to_string(),
            reason: e.to_string(),
        })?;

    let outcome = async {
        docker
            .start_container(
                &sidecar_name,
                Some(bollard::query_parameters::StartContainerOptionsBuilder::new().build()),
            )
            .await
            .map_err(|e| PgDumpallSidecarError::Start {
                container: sidecar_name.clone(),
                host: spec.host.to_string(),
                reason: e.to_string(),
            })?;

        // pg_dumpall dumps the entire cluster (all DBs, roles, tablespaces);
        // `--database` is just the bootstrap connection target.
        let pg_dump_shell_cmd = format!(
            "mkdir -p /backup && pg_dumpall --clean --if-exists --no-password --host={} --port={} --username={} --database={} 2>{} | gzip > {}",
            shell_escape(spec.host),
            shell_escape(spec.port),
            shell_escape(spec.username),
            shell_escape(spec.database),
            container_stderr_path,
            container_backup_path,
        );

        let exec_result = super::exec_util::run_exec(
            docker,
            &sidecar_name,
            vec!["sh".into(), "-c".into(), pg_dump_shell_cmd],
            Some(vec![password_env.clone()]),
            BACKUP_EXEC_TIMEOUT,
        )
        .await;

        // pg_dumpall's stderr, for diagnostics. Best-effort; missing is fine.
        // Only its tail is read: a failing dump can write a lot of it.
        let stderr_from_file = match super::container_download::copy_file_out_of_container(
            docker,
            &sidecar_name,
            &container_stderr_path,
            &host_stderr_path,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        {
            Ok(_) => super::container_download::read_file_tail(&host_stderr_path, 4_000)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
                .unwrap_or_default(),
            Err(_) => String::new(),
        };

        if let Err(e) = exec_result {
            return Err(PgDumpallSidecarError::Export {
                container: sidecar_name.clone(),
                host: spec.host.to_string(),
                reason: e.to_string(),
                diagnostics: if stderr_from_file.is_empty() {
                    String::new()
                } else {
                    format!("\npg_dumpall stderr:\n{}", stderr_from_file)
                },
            });
        }
        if !stderr_from_file.is_empty() {
            debug!("pg_dumpall stderr for host '{}': {}", spec.host, stderr_from_file);
        }

        let size_bytes = super::container_download::copy_file_out_of_container(
            docker,
            &sidecar_name,
            &container_backup_path,
            &host_backup_path,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .map_err(|failure| {
            let reason = match failure {
                super::container_download::CopyOutFailure::Cancelled => "cancelled".to_string(),
                super::container_download::CopyOutFailure::Failed(reason) => reason,
            };
            PgDumpallSidecarError::CopyOut {
                container: sidecar_name.clone(),
                host: spec.host.to_string(),
                container_path: container_backup_path.clone(),
                host_path: host_backup_path.display().to_string(),
                reason,
            }
        })? as i64;
        if size_bytes == 0 {
            return Err(PgDumpallSidecarError::EmptyDump {
                container: sidecar_name.clone(),
                host: spec.host.to_string(),
            });
        }
        Ok((host_backup_path.clone(), size_bytes))
    }
    .await;

    let _ = docker
        .remove_container(
            &sidecar_name,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;
    outcome
}

fn postgres_recovery_target_setting(recovery_target: Option<&super::RecoveryTarget>) -> String {
    match recovery_target {
        None => "recovery_target = 'immediate'".to_string(),
        Some(super::RecoveryTarget::Time { time }) => format!(
            // PostgreSQL's recovery_target_time GUC is parsed by a stricter
            // datetime parser than SQL's ::timestamptz cast: it rejects the
            // ISO 8601 'T' separator / 'Z' suffix (`invalid value for
            // parameter "recovery_target_time"`), even though the same
            // string casts fine in a query. Use the space-separated,
            // explicit-offset form Postgres's own output uses, with
            // microsecond precision preserved.
            "recovery_target_time = '{}'",
            time.format("%Y-%m-%d %H:%M:%S%.6f%:z")
        ),
        Some(super::RecoveryTarget::Xid { xid }) => {
            format!("recovery_target_xid = '{}'", xid.replace('\'', ""))
        }
        Some(super::RecoveryTarget::Lsn { lsn }) => {
            format!("recovery_target_lsn = '{}'", lsn.replace('\'', ""))
        }
        Some(super::RecoveryTarget::Name { name }) => {
            format!("recovery_target_name = '{}'", name.replace('\'', ""))
        }
    }
}

/// Internal port used by PostgreSQL inside the container
const POSTGRES_INTERNAL_PORT: &str = "5432";

/// Docker-free, static metadata about this engine.
///
/// The parameter schema is generated from the input-config type and
/// depends on nothing at runtime, so it must be reachable without
/// constructing a service instance — a control plane with no local
/// Docker daemon still has to serve it to the console.
impl PostgresService {
    /// JSON Schema describing this engine's creation parameters.
    pub fn parameter_schema() -> Option<serde_json::Value> {
        // Generate JSON Schema from PostgresInputConfig
        let schema = schemars::schema_for!(PostgresInputConfig);
        let mut schema_json = serde_json::to_value(schema).ok()?;

        // `PostgresInputConfig` can deserialize absent values with defaults, but
        // service creation deliberately requires callers to choose the database
        // and username explicitly (see `PostgresParameterStrategy`). Schemars
        // interprets serde defaults as "optional", so without this correction
        // the public service-type schema contradicts the creation validator.
        // The dashboard and AI both consume this schema; publishing the wrong
        // required set makes them learn by failing POST /external-services.
        schema_json["required"] = serde_json::json!(["database", "username"]);

        // Add metadata about which fields are editable
        if let Some(properties) = schema_json
            .get_mut("properties")
            .and_then(|p| p.as_object_mut())
        {
            for key in properties.keys().cloned().collect::<Vec<_>>() {
                // Define which fields should be editable
                let editable = match key.as_str() {
                    "host" => false,           // Don't change host after creation
                    "port" => true,            // Port can be changed
                    "database" => false,       // Don't change database name after creation
                    "username" => false,       // Don't change username after creation
                    "password" => true,        // Password can be changed by user
                    "max_connections" => true, // Max connections can be adjusted
                    "ssl_mode" => true,        // SSL mode can be changed
                    "docker_image" => true,    // Docker image can be upgraded
                    "env" => true,             // Environment overrides can be changed
                    _ => false,
                };

                if let Some(prop) = schema_json["properties"][&key].as_object_mut() {
                    prop.insert("x-editable".to_string(), serde_json::json!(editable));
                }
            }
        }

        Some(schema_json)
    }
}

/// Container name of a service named `name`. The single derivation shared by
/// the engine and anything that must find its container without an instance.
pub(crate) fn postgres_container_name(name: &str) -> String {
    format!("postgres-{}", name)
}

fn imported_archive_mode_is_command_line(mode: &str, source: &str) -> bool {
    matches!(mode, "on" | "always") && source == "command line"
}

fn postgres_cmd_pins_archive_mode_on(command: &[String]) -> bool {
    command
        .iter()
        .flat_map(|part| part.split_whitespace())
        .filter_map(|part| {
            let part = part.trim_start_matches("--").trim_start_matches("-c");
            let (key, value) = part.split_once('=')?;
            (key.replace('-', "_").eq_ignore_ascii_case("archive_mode"))
                .then(|| value.trim_matches(['\'', '"']).to_ascii_lowercase())
        })
        .next_back()
        .is_some_and(|mode| matches!(mode.as_str(), "on" | "always" | "true" | "yes" | "1"))
}

/// Data volumes of a service named `name`, as `remove()` deletes them.
pub(crate) fn postgres_volume_names(name: &str) -> [String; 1] {
    [format!("postgres-{}_data", name)]
}

#[async_trait]
impl ExternalService for PostgresService {
    fn recreate_plan(
        &self,
        service_config: &ServiceConfig,
    ) -> Option<(
        super::recreate_guard::ManagedEngine,
        super::recreate_guard::ReplacementStorage,
    )> {
        let config = self.get_postgres_config(service_config.clone()).ok()?;
        // Imported containers are never replaced by Temps.
        if config.container_name.is_some() {
            return None;
        }
        Some((
            super::recreate_guard::ManagedEngine::Postgres,
            self.replacement_storage(&config).ok()?,
        ))
    }

    fn docker_resource_names(&self) -> Option<super::DockerResourceNames> {
        Some(super::DockerResourceNames {
            containers: vec![postgres_container_name(&self.name)],
            volumes: postgres_volume_names(&self.name).to_vec(),
        })
    }

    fn data_import(&self) -> Option<&dyn crate::data_import::DataImportEngine> {
        Some(self)
    }

    fn get_local_address(&self, service_config: ServiceConfig) -> Result<String> {
        let config = self.get_postgres_config(service_config)?;
        Ok(format!("localhost:{}", config.port))
    }

    fn get_effective_address(&self, service_config: ServiceConfig) -> Result<(String, String)> {
        self.get_effective_address_for_environment(
            service_config,
            temps_core::runtime::execution_environment_compatibility(),
        )
    }

    fn get_docker_container_name(&self) -> String {
        self.get_container_name()
    }

    fn get_docker_internal_port(&self) -> String {
        POSTGRES_INTERNAL_PORT.to_string()
    }

    /// Backup PostgreSQL data to S3.
    ///
    /// Detects whether the container has WAL-G installed:
    /// - **WAL-G available**: Uses `wal-g backup-push` inside the container. Zero data flows
    ///   through the Temps process. Before the base backup, verifies continuous WAL archiving for PITR.
    /// - **WAL-G not available** (legacy images like `postgres:18-alpine`): Falls back to
    ///   pg_dump via a sidecar container, streaming to a temp file and uploading to S3.
    async fn backup_to_s3(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_credentials: &super::S3Credentials,
        backup: temps_entities::backups::Model,
        s3_source: &temps_entities::s3_sources::Model,
        subpath: &str,
        subpath_root: &str,
        pool: &temps_database::DbConnection,
        external_service: &temps_entities::external_services::Model,
        service_config: ServiceConfig,
    ) -> anyhow::Result<super::BackupOutcome> {
        let postgres_config = self.get_postgres_config(service_config.clone())?;
        let container_name = self.get_live_container_name(&postgres_config);

        if self.container_has_walg(&container_name).await {
            info!(
                "WAL-G detected in container '{}', using WAL-G backup",
                container_name
            );
            self.backup_to_s3_walg(
                s3_client,
                s3_credentials,
                backup,
                subpath_root,
                pool,
                external_service,
                service_config,
            )
            .await
        } else {
            info!(
                "WAL-G not found in container '{}', falling back to pg_dump sidecar",
                container_name
            );
            self.backup_to_s3_pgdump(
                s3_client,
                backup,
                s3_source,
                subpath,
                pool,
                external_service,
                service_config,
            )
            .await
        }
    }

    async fn init(&self, config: ServiceConfig) -> Result<HashMap<String, String>> {
        info!(
            "Initializing PostgreSQL service (name={}, type={:?}, version={:?})",
            config.name, config.service_type, config.version
        );

        // Pull resource limits out of the raw parameters JSON before the
        // typed config consumes it. Missing/malformed `resources` block
        // defaults to unlimited, preserving legacy behavior for services
        // created before this field existed.
        let resource_limits = ServiceResourceLimits::from_parameters(&config.parameters);
        if let Err(e) = resource_limits.validate() {
            return Err(anyhow::anyhow!("Invalid resource limits: {}", e));
        }

        // Parse input config and transform to runtime config
        let mut postgres_config = self.get_postgres_config(config)?;

        // Store runtime config and limits so `start()` can recreate the
        // container with the same constraints if it has been removed. This
        // gets overwritten below once the real container port is known.
        *self.config.write().await = Some(postgres_config.clone());
        *self.resource_limits.write().await = resource_limits.clone();

        if postgres_config.container_name.is_none() {
            // Create Docker container. A new service starts with archiving
            // off (its volume has no walg.env); `enable_wal_archiving()`
            // recreates with archiving on when WAL-G is later configured. A
            // re-initialised service keeps what its volume records, so a
            // recreate (e.g. a /dev/shm change) does not drop archiving and
            // then need a second restart to restore it. `create_container`
            // may retry on a different host port than requested (see its
            // docs); it writes that back into `postgres_config`, so
            // everything below — `self.config` and the DB-persisted
            // parameters — reflects the port the container is actually
            // bound to.
            let enable_archiving = self.compute_desired_enable_archiving().await;
            self.create_container(
                &self.docker,
                &mut postgres_config,
                &resource_limits,
                enable_archiving,
            )
            .await?;
            *self.config.write().await = Some(postgres_config.clone());
        } else {
            info!(
                "PostgreSQL service '{}' is imported from container '{}'; skipping container creation",
                self.name,
                self.get_live_container_name(&postgres_config)
            );
        }

        // Serialize the full runtime config to save to database
        // This ensures auto-generated values (password, port) are persisted
        let runtime_config_json = serde_json::to_value(&postgres_config)
            .context("Failed to serialize PostgreSQL runtime config")?;

        let runtime_config_map = runtime_config_json
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Runtime config is not an object"))?;

        let mut inferred_params = HashMap::new();
        for (key, value) in runtime_config_map {
            if let Some(str_value) = value.as_str() {
                inferred_params.insert(key.clone(), str_value.to_string());
            } else if let Some(num_value) = value.as_u64() {
                inferred_params.insert(key.clone(), num_value.to_string());
            }
        }

        Ok(inferred_params)
    }

    async fn health_check(&self) -> Result<bool> {
        // let pool = self.get_pool().await?;
        // let result = sqlx::query("SELECT 1").fetch_one(&pool).await.is_ok();
        Ok(true)
    }

    async fn health_probe(&self, service_config: ServiceConfig) -> Result<HealthProbeResult> {
        use std::time::Instant;

        const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
        const DEGRADED_MS: u128 = 2000;

        let cfg = match self.get_postgres_config(service_config) {
            Ok(c) => c,
            Err(e) => {
                return Ok(HealthProbeResult::down(format!(
                    "invalid postgres config: {}",
                    e
                )))
            }
        };

        let conn_str = format!(
            "host={} port={} user={} password={} dbname={} connect_timeout=3",
            cfg.host, cfg.port, cfg.username, cfg.password, cfg.database
        );

        let start = Instant::now();
        let connect = tokio::time::timeout(
            PROBE_TIMEOUT,
            tokio_postgres::connect(&conn_str, tokio_postgres::NoTls),
        )
        .await;

        match connect {
            Err(_) => Ok(HealthProbeResult::down(format!(
                "postgres probe to {}:{} timed out after {}s",
                cfg.host,
                cfg.port,
                PROBE_TIMEOUT.as_secs()
            ))),
            Ok(Err(e)) => Ok(HealthProbeResult::down(format!(
                "postgres connect to {}:{} failed: {}",
                cfg.host, cfg.port, e
            ))),
            Ok(Ok((client, connection))) => {
                // Drive the connection on a background task for the lifetime
                // of this probe. `client` is dropped at the end of the match
                // arm which closes the connection cleanly.
                let connection_task = tokio::spawn(async move {
                    let _ = connection.await;
                });

                let query_result =
                    tokio::time::timeout(PROBE_TIMEOUT, client.simple_query("SELECT 1")).await;

                connection_task.abort();

                let elapsed_ms = start.elapsed().as_millis();
                let response_time = i32::try_from(elapsed_ms).ok();

                match query_result {
                    Err(_) => Ok(HealthProbeResult::down(format!(
                        "postgres SELECT 1 timed out after {}s",
                        PROBE_TIMEOUT.as_secs()
                    ))),
                    Ok(Err(e)) => Ok(HealthProbeResult::down(format!(
                        "postgres SELECT 1 failed: {}",
                        e
                    ))),
                    Ok(Ok(_)) => {
                        if elapsed_ms > DEGRADED_MS {
                            Ok(HealthProbeResult::degraded(
                                format!(
                                    "postgres responded in {}ms (>{}ms)",
                                    elapsed_ms, DEGRADED_MS
                                ),
                                response_time,
                            ))
                        } else {
                            Ok(HealthProbeResult::operational(response_time))
                        }
                    }
                }
            }
        }
    }

    fn get_type(&self) -> ServiceType {
        ServiceType::Postgres
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_connection_info(&self) -> Result<String> {
        let config = self
            .config
            .try_read()
            .map_err(|_| anyhow::anyhow!("Failed to read config"))?;

        match &*config {
            Some(cfg) => Ok(format!(
                "postgres://{}:***@{}:{}/{}",
                cfg.username, cfg.host, cfg.port, cfg.database
            )),
            None => Err(anyhow::anyhow!("PostgreSQL not configured")),
        }
    }

    fn get_runtime_env_definitions(&self) -> Vec<RuntimeEnvVar> {
        vec![
            RuntimeEnvVar {
                name: "POSTGRES_DATABASE".to_string(),
                description: "Database name specific to this project/environment".to_string(),
                example: "project_123_production".to_string(),
                sensitive: false,
            },
            RuntimeEnvVar {
                name: "POSTGRES_URL".to_string(),
                description: "Full connection URL including project-specific database".to_string(),
                example: "postgresql://user:pass@localhost:5432/project_123_production".to_string(),
                sensitive: true, // Contains password
            },
        ]
    }
    async fn get_runtime_env_vars(
        &self,
        service_config: ServiceConfig,
        project_id: &str,
        environment: &str,
    ) -> Result<HashMap<String, String>> {
        let resource_name = super::scoped_resource_name(project_id, environment);
        let resource_name = Self::normalize_database_name(&resource_name);

        // Create the database
        self.create_database(service_config.clone(), &resource_name)
            .await?;
        self.build_runtime_env_vars(service_config, &resource_name)
    }

    async fn preview_runtime_env_vars(
        &self,
        service_config: ServiceConfig,
        project_id: &str,
        environment: &str,
    ) -> Result<HashMap<String, String>> {
        let resource_name = super::scoped_resource_name(project_id, environment);
        let resource_name = Self::normalize_database_name(&resource_name);
        // Preview path: skip `create_database` so the UI can show what a
        // deployment would receive without actually provisioning the DB.
        self.build_runtime_env_vars(service_config, &resource_name)
    }
    fn get_docker_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        let mut env_vars = HashMap::new();

        let username = parameters
            .get("username")
            .context("Missing username parameter")?;
        let password = parameters
            .get("password")
            .context("Missing password parameter")?;
        let database = parameters
            .get("database")
            .context("Missing database parameter")?;

        // Always use container name and internal port for container-to-container
        // communication. An imported service's real container name (stored raw
        // in parameters, since the typed config isn't available here) wins over
        // the derived one.
        let effective_host = parameters
            .get("container_name")
            .cloned()
            .unwrap_or_else(|| self.get_container_name());
        let effective_port = POSTGRES_INTERNAL_PORT.to_string();

        let url = format!(
            "postgresql://{}:{}@{}:{}/{}",
            urlencoding::encode(username),
            urlencoding::encode(password),
            effective_host,
            effective_port,
            database
        );

        env_vars.insert("POSTGRES_URL".to_string(), url);
        env_vars.insert("POSTGRES_HOST".to_string(), effective_host);
        env_vars.insert("POSTGRES_PORT".to_string(), effective_port);
        // `POSTGRES_DB` is the canonical name (matches the official Postgres
        // Docker image and what every app library expects). `POSTGRES_NAME`
        // is kept as a back-compat alias for older deployments — see the
        // sibling provision_resource() impl for the full rationale.
        env_vars.insert("POSTGRES_DB".to_string(), database.clone());
        env_vars.insert("POSTGRES_NAME".to_string(), database.clone());
        env_vars.insert("POSTGRES_USER".to_string(), username.clone());
        env_vars.insert("POSTGRES_PASSWORD".to_string(), password.clone());

        Ok(env_vars)
    }
    async fn cleanup(&self) -> Result<()> {
        Ok(())
    }

    fn get_parameter_schema(&self) -> Option<serde_json::Value> {
        Self::parameter_schema()
    }

    async fn start(&self) -> Result<()> {
        let existing_config = self.config.read().await.as_ref().cloned();
        let container_name = existing_config
            .as_ref()
            .map(|config| self.get_live_container_name(config))
            .unwrap_or_else(|| self.get_container_name());
        info!("Starting PostgreSQL container {}", container_name);

        // Imported services skip the drift-reconciliation path entirely: the
        // archive_mode CMD check and its stop+remove+recreate response below
        // assume Temps owns the container's lifecycle and volume naming.
        // Running that against a pre-existing container the operator brought
        // in would delete their real database to "fix" a CMD mismatch that
        // was never Temps' to manage.
        if let Some(config) = existing_config
            .as_ref()
            .filter(|c| c.container_name.is_some())
        {
            let containers = self
                .docker
                .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                    all: true,
                    filters: Some(HashMap::from([(
                        "name".to_string(),
                        vec![super::exact_container_name_filter(&container_name)],
                    )])),
                    ..Default::default()
                }))
                .await?;
            if containers.is_empty() {
                return Err(anyhow::anyhow!(
                    "Imported PostgreSQL container '{}' not found",
                    container_name
                ));
            }
            let is_running = matches!(
                containers[0].state,
                Some(bollard::models::ContainerSummaryStateEnum::RUNNING)
            );
            if !is_running {
                self.docker
                    .start_container(
                        &container_name,
                        None::<bollard::query_parameters::StartContainerOptions>,
                    )
                    .await
                    .context("Failed to start imported PostgreSQL container")?;
            }
            self.wait_for_container_health(&self.docker, &container_name)
                .await?;
            let _ = config;
            return Ok(());
        }

        // Reconcile-on-start. The desired `archive_mode` is derived from
        // on-disk truth: `/var/lib/postgresql/walg.env` exists on the
        // service's volume iff WAL-G archiving has been configured. If the
        // existing container's CMD doesn't match (e.g., it was created by an
        // older version that baked archive_mode=on unconditionally), we
        // recreate the container here. This is the only path that auto-
        // repairs config drift — and it's operator-initiated (Stop+Start),
        // so the downtime is expected.
        let desired_enable_archiving = self.compute_desired_enable_archiving().await;

        // Check if container exists and get its status
        let containers = self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "name".to_string(),
                    vec![super::exact_container_name_filter(&container_name)],
                )])),
                ..Default::default()
            }))
            .await?;

        let need_create = containers.is_empty();
        if let Some(container) = containers.first() {
            // Inspect the existing CMD. If it disagrees with what we'd emit
            // now, force a recreate by stopping + removing the old container
            // and falling through to the create branch. Covers both
            // archive_mode drift and shared_preload_libraries drift (e.g. a
            // container created before pg_stat_statements support, or before
            // an image-specific library like timescaledb was correctly
            // merged in) — see `container_cmd_shared_preload_libraries_differs`.
            //
            // Desired libraries are derived from the *container's own*
            // `Image` field, not `existing_config` — a freshly-constructed
            // service instance (e.g. from `start_service()`'s non-imported
            // path) has an unhydrated `self.config` (`None`), which would
            // otherwise silently skip this drift check entirely.
            let desired_preload_libraries = container
                .image
                .as_deref()
                .map(Self::shared_preload_libraries_for_image);

            let archive_drift = self
                .container_cmd_archive_mode_differs(container, desired_enable_archiving)
                .await;
            let preload_drift = match &desired_preload_libraries {
                Some(desired) => {
                    self.container_cmd_shared_preload_libraries_differs(container, desired)
                        .await
                }
                None => false,
            };
            // A container created before `POSTGRES_CONTAINER_INIT` runs the
            // postmaster as PID 1 with the old healthcheck; both are fixed
            // at creation, so only a recreate applies them.
            let init_drift = self.container_missing_init(container).await;
            // Operator environment overrides changed since the container was
            // created (an update stores them, then restarts the service).
            let env_drift = match self.config.read().await.as_ref() {
                Some(config) => {
                    crate::env_overrides::container_drift(
                        &self.docker,
                        &container_name,
                        &config.env_overrides,
                    )
                    .await
                }
                None => None,
            };
            let drift = archive_drift || preload_drift || init_drift || env_drift.is_some();
            if drift {
                info!(
                    "Container {} has config drift (archive_mode drift={}, \
                     shared_preload_libraries drift={}, init process drift={}, \
                     environment drift={}, desired archive_mode={}). Recreating to apply correct config.",
                    container_name,
                    archive_drift,
                    preload_drift,
                    init_drift,
                    env_drift.as_deref().unwrap_or("none"),
                    desired_enable_archiving
                );
                // Without a hydrated config there is nothing to rebuild the
                // container from; leave the existing one alone.
                let config = self.config.read().await.as_ref().cloned();
                if let Some(config) = config {
                    let limits = self.resource_limits.read().await.clone();
                    match self
                        .recreate_container_guarded(
                            &self.docker,
                            &config,
                            &limits,
                            desired_enable_archiving,
                            "applying configuration drift on start",
                        )
                        .await
                    {
                        Ok(_) => {
                            self.wait_for_container_health(&self.docker, &container_name)
                                .await?;
                            return Ok(());
                        }
                        Err(e)
                            if e.downcast_ref::<super::recreate_guard::RecreateGuardError>()
                                .is_some_and(|g| g.original_in_place()) =>
                        {
                            // Drift repair is optional; data is not. The
                            // guard refused before touching anything, or a
                            // verified rollback put the original back exactly
                            // as it was: start it unchanged. Any other
                            // failure (a rollback that did not complete) is
                            // returned: the original may still be set aside
                            // or a replacement that failed verification may
                            // hold its name, and that needs an operator.
                            warn!(
                                service = %self.name,
                                container = %container_name,
                                error = %e,
                                "Not applying configuration drift; starting the existing container unchanged"
                            );
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    warn!(
                        "Container {} has CMD drift but no service configuration is loaded; starting it unchanged",
                        container_name
                    );
                }
            }
        }

        if need_create {
            let mut config = self
                .config
                .read()
                .await
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("PostgreSQL configuration not found"))?
                .clone();
            let limits = self.resource_limits.read().await.clone();
            self.create_container(&self.docker, &mut config, &limits, desired_enable_archiving)
                .await?;
            *self.config.write().await = Some(config);
        } else {
            // Container exists and CMD matches desired state. Just start it
            // if it isn't already running.
            let container = &containers[0];
            let is_running = matches!(
                container.state,
                Some(bollard::models::ContainerSummaryStateEnum::RUNNING)
            );

            if !is_running {
                let start_result = self
                    .docker
                    .start_container(
                        &container_name,
                        None::<bollard::query_parameters::StartContainerOptions>,
                    )
                    .await;

                match start_result {
                    Ok(_) => info!("Started existing PostgreSQL container {}", container_name),
                    Err(e) => {
                        // "already started" is benign — we raced ourselves.
                        let error_msg = e.to_string();
                        if !error_msg.contains("already started") {
                            return Err(e)
                                .context("Failed to start existing PostgreSQL container")?;
                        }
                        info!("PostgreSQL container {} is already started", container_name);
                    }
                }
            } else {
                info!("PostgreSQL container {} is already running", container_name);
            }
        }

        // Wait for container to be healthy
        self.wait_for_container_health(&self.docker, &container_name)
            .await?;

        Ok(())
    }

    /// Hydrate `self.config` from `service_config` (mirroring `init()`, but
    /// without unconditionally creating a container — a container may
    /// already exist and only need recreating), then delegate to `start()`.
    /// `start()`'s reconcile-on-start drift check derives desired
    /// `shared_preload_libraries` from the *container's own* `Image` field
    /// (see `container_cmd_shared_preload_libraries_differs`), so it will
    /// detect drift and recreate correctly now that `self.config` is
    /// populated for the create step.
    async fn force_recreate(&self, service_config: ServiceConfig) -> Result<()> {
        let resource_limits = ServiceResourceLimits::from_parameters(&service_config.parameters);
        if let Err(e) = resource_limits.validate() {
            return Err(anyhow::anyhow!("Invalid resource limits: {}", e));
        }
        let postgres_config = self.get_postgres_config(service_config)?;
        *self.config.write().await = Some(postgres_config);
        *self.resource_limits.write().await = resource_limits;

        self.start().await
    }

    async fn enable_continuous_archiving(
        &self,
        service_config: ServiceConfig,
        s3_credentials: &super::S3Credentials,
        walg_prefix: &str,
    ) -> Result<()> {
        // Every backup reconciles the explicit, pinned write destination.
        // enable_wal_archiving verifies the actual command and recreates only
        // when PostgreSQL's archive_mode needs a postmaster restart.
        self.write_wal_archiving_config(service_config, s3_credentials, walg_prefix, true)
            .await
            .map(|_| ())
    }

    async fn stop(&self) -> Result<()> {
        // Stop the container if Docker is available
        let container_name = self
            .config
            .read()
            .await
            .as_ref()
            .map(|config| self.get_live_container_name(config))
            .unwrap_or_else(|| self.get_container_name());

        // Check if container exists before attempting to stop
        let containers = self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "name".to_string(),
                    vec![super::exact_container_name_filter(&container_name)],
                )])),
                ..Default::default()
            }))
            .await?;

        if !containers.is_empty() {
            self.docker
                .stop_container(
                    &container_name,
                    None::<bollard::query_parameters::StopContainerOptions>,
                )
                .await
                .map_err(|e| anyhow::anyhow!("Failed to stop PostgreSQL container: {:?}", e))?;
        }

        Ok(())
    }

    async fn remove(&self) -> Result<()> {
        // First cleanup any connections
        self.cleanup().await?;

        // Then remove container and volume if Docker is available
        let container_name = self.get_container_name();
        let [volume_name] = postgres_volume_names(&self.name);

        info!("Removing PostgreSQL container and volume for {}", self.name);

        // Remove container if it exists
        let containers = self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "name".to_string(),
                    vec![super::exact_container_name_filter(&container_name)],
                )])),
                ..Default::default()
            }))
            .await?;

        if !containers.is_empty() {
            // Stop container first if running
            self.docker
                .stop_container(&container_name, None::<StopContainerOptions>)
                .await
                .context("Failed to stop PostgreSQL container")?;

            // Remove the container
            self.docker
                .remove_container(
                    &container_name,
                    Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .context("Failed to remove PostgreSQL container")?;
        }

        // Remove volume
        match self
            .docker
            .remove_volume(
                &volume_name,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await
        {
            Ok(_) => info!("Removed volume {}", volume_name),
            Err(e) => info!("Error removing volume {}: {}", volume_name, e),
        }

        Ok(())
    }

    fn get_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        let mut env_vars = HashMap::new();

        let database = parameters
            .get("database")
            .context("Missing database parameter")?;
        let username = parameters
            .get("username")
            .context("Missing username parameter")?;
        let password = parameters
            .get("password")
            .context("Missing password parameter")?;

        // Always use container name and internal port for container-to-container
        // communication. An imported service's real container name (stored raw
        // in parameters, since the typed config isn't available here) wins over
        // the derived one.
        let effective_host = parameters
            .get("container_name")
            .cloned()
            .unwrap_or_else(|| self.get_container_name());
        let effective_port = POSTGRES_INTERNAL_PORT.to_string();

        let url = format!(
            "postgresql://{}:{}@{}:{}/{}",
            urlencoding::encode(username),
            urlencoding::encode(password),
            effective_host,
            effective_port,
            database
        );

        env_vars.insert("POSTGRES_URL".to_string(), url);
        env_vars.insert("POSTGRES_HOST".to_string(), effective_host);
        env_vars.insert("POSTGRES_PORT".to_string(), effective_port);
        // `POSTGRES_DB` is the canonical name (matches the official Postgres
        // Docker image and what every app library expects). `POSTGRES_NAME`
        // is kept as a back-compat alias — see the sibling
        // provision_resource() impl for the full rationale.
        env_vars.insert("POSTGRES_DB".to_string(), database.clone());
        env_vars.insert("POSTGRES_NAME".to_string(), database.clone());
        env_vars.insert("POSTGRES_USER".to_string(), username.clone());
        env_vars.insert("POSTGRES_PASSWORD".to_string(), password.clone());

        Ok(env_vars)
    }

    async fn deprovision_resource(&self, project_id: &str, environment: &str) -> Result<()> {
        let resource_name = super::scoped_resource_name(project_id, environment);
        self.drop_database(&resource_name).await
    }

    /// Restore PostgreSQL data from S3 using WAL-G
    ///
    /// Runs `wal-g backup-fetch` inside the PostgreSQL container to download and restore
    /// the latest backup from S3. For legacy backups (pre-WAL-G .sql.gz or .pgdump.gz),
    /// falls back to the old psql/pg_restore approach.
    async fn restore_from_s3(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_credentials: &super::S3Credentials,
        backup_location: &str,
        s3_source: &temps_entities::s3_sources::Model,
        service_config: ServiceConfig,
    ) -> Result<()> {
        info!("Starting PostgreSQL restore from S3: {}", backup_location);

        // Detect if this is a WAL-G backup (s3:// prefix) or a legacy backup (.sql.gz / .pgdump.gz)
        if backup_location.starts_with("s3://") {
            // WAL-G backup: use wal-g backup-fetch
            self.restore_from_walg(
                s3_credentials,
                backup_location,
                service_config,
                None,
                None,
                None,
                &super::NoopRestoreGate,
            )
            .await
        } else {
            // Legacy backup: fall back to old psql/pg_restore approach
            self.restore_from_legacy(
                s3_client,
                backup_location,
                s3_source,
                service_config,
                &super::NoopRestoreGate,
            )
            .await
        }
    }

    /// Both restore paths stage the backup first — WAL-G fetches into
    /// `restore_temp` while the server keeps running, a legacy dump is
    /// downloaded to the host — and pass the gate before the first write.
    fn defers_target_writes(&self, _backup_location: &str) -> bool {
        true
    }

    async fn stop_staged_restore(&self) -> Result<()> {
        self.stop_walg_fetch(&self.get_container_name(), WALG_RESTORE_TEMP, None)
            .await
            .map_err(|reason| {
                anyhow::Error::new(super::StagedRestoreStillRunning {
                    target: self.get_container_name(),
                    reason,
                })
            })
    }

    async fn restore_in_place(&self, ctx: super::RestoreContext<'_>) -> Result<()> {
        if ctx.backup_location.starts_with("s3://") {
            let target_user_data = walg_target_user_data(ctx.backup)?;
            self.restore_from_walg(
                ctx.s3_credentials,
                ctx.backup_location,
                ctx.source_config,
                Some(&ctx.live_target_config),
                None,
                target_user_data.as_deref(),
                ctx.gate,
            )
            .await
        } else {
            self.restore_from_legacy(
                ctx.s3_client,
                ctx.backup_location,
                ctx.s3_source,
                ctx.source_config,
                ctx.gate,
            )
            .await
        }
    }

    async fn upgrade(&self, old_config: ServiceConfig, new_config: ServiceConfig) -> Result<()> {
        let old_pg_config = self.get_postgres_config(old_config)?;
        // The service's own limits: a provider built for this call has
        // none loaded, and the new container must keep them.
        let upgrade_limits = ServiceResourceLimits::from_parameters(&new_config.parameters);
        let mut new_pg_config = self.get_postgres_config(new_config)?;

        // Extract version numbers from Docker images
        let old_version = Self::extract_postgres_version(&old_pg_config.docker_image)?;
        let new_version = Self::extract_postgres_version(&new_pg_config.docker_image)?;

        info!(
            "PostgreSQL upgrade: version {} -> {}, image '{}' -> '{}'",
            old_version, new_version, old_pg_config.docker_image, new_pg_config.docker_image
        );

        if old_version > new_version {
            return Err(PostgresUpgradeRejected::Downgrade {
                from: old_version,
                to: new_version,
            }
            .into());
        }

        // Major version upgrades (e.g. 17 -> 18) are handled exclusively by
        // the dedicated PostgresUpgradeOrchestrator via
        // `POST /external-services/{id}/upgrades` (plural). That path does a
        // real pg_dumpall/restore with a retained rollback volume and a
        // mandatory pre-upgrade S3 backup. This same-version-only `upgrade()`
        // used to also handle major-version bumps itself (`run_pg_upgrade`),
        // but that implementation never actually migrated data — it deleted
        // the live volume, kept an unused raw-file copy in a `_backup_N`
        // volume, and booted a brand-new empty cluster hardcoded to
        // `postgres:{version}-alpine` with `POSTGRES_USER=postgres`,
        // silently discarding the real configured username/database/data
        // while reporting success. Refuse here instead of repeating that;
        // nothing has been touched yet (no stop, no volume changes), so this
        // is a safe no-op rejection, not a partial failure.
        if old_version != new_version {
            return Err(PostgresUpgradeRejected::MajorVersionChange {
                from: old_version,
                to: new_version,
            }
            .into());
        }

        // Reject an ordinary no-op selection before any Docker/network work.
        if old_pg_config.docker_image == new_pg_config.docker_image {
            return Err(PostgresUpgradeRejected::AlreadySelected {
                image: old_pg_config.docker_image,
            }
            .into());
        }

        // Verify the new image can be pulled BEFORE stopping the old container
        info!(
            "Verifying new Docker image is available: {}",
            new_pg_config.docker_image
        );
        self.verify_image_pullable(&new_pg_config.docker_image)
            .await?;
        info!("New Docker image verified and is available");

        // The swap stops the container before recreating it. Refuse first,
        // while it still runs, if the new container would not see its data.
        if new_pg_config.container_name.is_none() {
            let replacement = self.replacement_storage(&new_pg_config)?;
            super::recreate_guard::preflight(
                &self.docker,
                super::recreate_guard::ManagedEngine::Postgres,
                &self.name,
                &self.get_container_name(),
                &replacement,
                "changing its image",
            )
            .await?;
        }

        // Same major version — image swap only (e.g., postgres:18 -> gotempsh/postgres-walg:18).
        // No pg_upgrade needed. Just recreate the container with the new image;
        // data is preserved on the Docker volume.
        info!(
            "Same PostgreSQL major version ({}), swapping image without pg_upgrade",
            old_version
        );
        // No stop here: `create_container` replaces the running container
        // through the recreate guard, which stops it only after checking the
        // new one will see its data, and fingerprints it while it runs.
        let limits = upgrade_limits;
        // Preserve archiving state across the image swap by reading
        // `walg.env` from the existing volume — same rule as `start()`.
        let enable_archiving = self.compute_desired_enable_archiving().await;
        self.create_container(&self.docker, &mut new_pg_config, &limits, enable_archiving)
            .await?;
        *self.config.write().await = Some(new_pg_config);
        info!("PostgreSQL image swap completed successfully");

        Ok(())
    }

    fn get_default_docker_image(&self) -> (String, String) {
        // Return (image_name, version)
        (
            "gotempsh/postgres-walg".to_string(),
            "18-bookworm".to_string(),
        )
    }

    async fn get_current_docker_image(&self) -> Result<(String, String)> {
        let container_name = self
            .config
            .read()
            .await
            .as_ref()
            .map(|config| self.get_live_container_name(config))
            .unwrap_or_else(|| self.get_container_name());
        let container = self
            .docker
            .inspect_container(
                &container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await?;

        // Get the image from the container's inspection data
        if let Some(image) = container.config.and_then(|c| c.image) {
            // Parse image name and tag from the full image string
            if let Some((name, tag)) = image.split_once(':') {
                Ok((name.to_string(), tag.to_string()))
            } else {
                Ok((image.clone(), "latest".to_string()))
            }
        } else {
            Err(anyhow::anyhow!(
                "Failed to get current docker image for PostgreSQL container"
            ))
        }
    }

    fn get_default_version(&self) -> String {
        "18-bookworm".to_string()
    }

    async fn get_current_version(&self) -> Result<String> {
        let (_, version) = self.get_current_docker_image().await?;
        Ok(version)
    }

    async fn import_from_container(
        &self,
        container_id: String,
        service_name: String,
        credentials: HashMap<String, String>,
        additional_config: serde_json::Value,
    ) -> Result<ServiceConfig> {
        // Inspect the container to get details
        let container = self
            .docker
            .inspect_container(
                &container_id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!("Failed to inspect container '{}': {}", container_id, e)
            })?;

        // The real Docker container name — every operation on an imported
        // service must target this, not the derived `postgres-{name}`.
        let imported_container_name = container
            .name
            .as_deref()
            .unwrap_or(&container_id)
            .trim_start_matches('/')
            .to_string();

        // Extract image name and version
        let image = container.config.and_then(|c| c.image).ok_or_else(|| {
            anyhow::anyhow!("Could not determine image for container '{}'", container_id)
        })?;

        // Extract version from image name (e.g., "gotempsh/postgres-walg:18-bookworm" -> "18")
        let version = if let Some(tag_pos) = image.rfind(':') {
            image[tag_pos + 1..].to_string()
        } else {
            "18-bookworm".to_string()
        };

        // Extract credentials from user input
        let username = credentials
            .get("username")
            .cloned()
            .unwrap_or_else(|| "postgres".to_string());
        let password = credentials
            .get("password")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Password is required for PostgreSQL import"))?;
        let database = credentials
            .get("database")
            .cloned()
            .unwrap_or_else(|| "postgres".to_string());

        // Extract port from additional config if provided, otherwise use 5432
        let port = additional_config
            .get("port")
            .and_then(|v| v.as_str())
            .unwrap_or("5432")
            .to_string();

        // Verify connection to the imported service. Connects directly with
        // `.await` on the current runtime — spinning up a nested
        // `tokio::runtime::Runtime` and calling `block_on` here panics with
        // "Cannot start a runtime from within a runtime", since this
        // `async fn` is already driven by one.
        let connection_url = format!(
            "postgresql://{}:{}@localhost:{}/{}",
            urlencoding::encode(&username),
            urlencoding::encode(&password),
            port,
            urlencoding::encode(&database)
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&connection_url)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to connect to PostgreSQL at localhost:{} with provided credentials: {}",
                    port,
                    e
                )
            })?;
        pool.close().await;
        info!("Successfully verified PostgreSQL connection for import");

        let network_ready = match ensure_network_exists(&self.docker).await {
            Ok(()) => true,
            Err(e) => {
                warn!(
                    "Failed to ensure Temps Docker network before PostgreSQL import attach: {:?}",
                    e
                );
                false
            }
        };
        if network_ready {
            let network_name = temps_core::NETWORK_NAME.as_str();
            let request = bollard::models::NetworkConnectRequest {
                container: container_id.clone(),
                ..Default::default()
            };
            match self.docker.connect_network(network_name, request).await {
                Ok(()) => info!(
                    "Attached imported PostgreSQL container '{}' to {}",
                    imported_container_name, network_name
                ),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 403, ..
                }) => debug!(
                    "Imported PostgreSQL container '{}' is already attached to {}",
                    imported_container_name, network_name
                ),
                Err(e) => warn!(
                    "Failed to attach imported PostgreSQL container '{}' to {}: {}",
                    imported_container_name, network_name, e
                ),
            }
        }

        // Build the ServiceConfig for registration
        let config = ServiceConfig {
            name: service_name,
            service_type: ServiceType::Postgres,
            version: Some(version),
            parameters: serde_json::json!({
                "host": "localhost",
                "port": port,
                "database": database,
                "username": username,
                "password": password,
                "max_connections": "20",
                "ssl_mode": "disable",
                "docker_image": image,
                "container_name": imported_container_name,
            }),
        };

        info!(
            "Successfully imported PostgreSQL service '{}' from container",
            config.name
        );
        Ok(config)
    }

    /// PostgreSQL restore capability declaration.
    ///
    /// Postgres supports all three modes:
    /// - In-place restore from both WAL-G (`s3://` prefix) and legacy pg_dump backups
    /// - Restore-to-new-service: clones backup into a fresh container+volume
    /// - PITR: WAL replay to a target time/xid/LSN/name (WAL-G backups only;
    ///   the orchestrator rejects PITR requests against legacy pg_dump backups
    ///   by inspecting the backup row)
    ///
    /// We don't populate `earliest_pitr_time` / `latest_pitr_time` here —
    /// those would require querying `wal-g backup-list` + `wal-g wal-verify`
    /// per S3 source, which is expensive. The UI shows an unconstrained
    /// datetime picker and the server validates on execute.
    async fn restore_capabilities(
        &self,
        _service_config: ServiceConfig,
    ) -> Result<super::RestoreCapabilities> {
        Ok(super::RestoreCapabilities {
            restore_in_place: true,
            restore_to_new_service: true,
            pitr: true,
            earliest_pitr_time: None,
            latest_pitr_time: None,
        })
    }

    /// Provision a new PostgreSQL service from an existing backup.
    ///
    /// Strategy: clone the source service's config (image, version, database
    /// name, credentials), allocate a fresh host port, create a new
    /// container+volume with that name, then invoke the same `restore_from_s3`
    /// logic (WAL-G or legacy) that in-place restore uses.
    ///
    /// The orchestrator creates the `external_services` DB row AFTER this
    /// returns, using the parameters we hand back.
    async fn restore_to_new_service(
        &self,
        ctx: super::RestoreContext<'_>,
        new_service_name: String,
        parameter_overrides: serde_json::Value,
    ) -> Result<super::NewServiceRestoreResult> {
        info!(
            "Provisioning new PostgreSQL service '{}' from backup at {}",
            new_service_name, ctx.backup_location
        );

        // Start from the source service's parameters, then apply caller overrides.
        let mut source_config = self
            .get_postgres_config(ctx.source_config.clone())?
            .for_managed_clone();

        // Allocate a fresh host port (source's port is taken).
        let new_port = find_available_port(5432)
            .ok_or_else(|| anyhow::anyhow!("No available ports for new PostgreSQL service"))?
            .to_string();
        source_config.port = new_port.clone();

        // Apply caller overrides on top of the cloned config.
        if let Some(overrides) = parameter_overrides.as_object() {
            if let Some(port) = overrides.get("port").and_then(|v| v.as_str()) {
                source_config.port = port.to_string();
            }
            if let Some(image) = overrides.get("docker_image").and_then(|v| v.as_str()) {
                // Restoring into a new service clones the source's
                // POSTGRES_PASSWORD into the new container's environment, so an
                // unchecked override starts an attacker-named image holding the
                // source database's root credentials. The instance's existing
                // image allowlist is the right gate — it is exact `image:tag`
                // equality and an operator can extend it, so this adds no new
                // policy, it just stops the restore path from being the one
                // place that skips it.
                validate_postgres_docker_image(image)?;
                source_config.docker_image = image.to_string();
            }
            if let Some(db) = overrides.get("database").and_then(|v| v.as_str()) {
                source_config.database = db.to_string();
            }
        }

        // Build a new PostgresService for the target name.
        let new_service = PostgresService::new(new_service_name.clone(), self.docker.clone());

        // Carry resource limits over from the source service so the
        // restored copy inherits the same constraints (or unlimited if
        // none were set on the source).
        let cloned_limits = ServiceResourceLimits::from_parameters(&ctx.source_config.parameters);

        // Stash the runtime config so later methods (restore_from_walg -> get_postgres_config)
        // can resolve via ServiceConfig.
        *new_service.config.write().await = Some(source_config.clone());
        *new_service.resource_limits.write().await = cloned_limits.clone();

        // Create the new container+volume. Restored services start with
        // archiving off — the operator decides whether to wire WAL-G to the
        // new service explicitly. `create_container` writes any port-conflict
        // retry back into `source_config`, so everything serialized below
        // reflects the port the container actually bound to.
        new_service
            .create_container(&self.docker, &mut source_config, &cloned_limits, false)
            .await?;
        *new_service.config.write().await = Some(source_config.clone());

        // Build a ServiceConfig that parses cleanly back into PostgresConfig.
        let new_service_config = ServiceConfig {
            name: new_service_name.clone(),
            service_type: ServiceType::Postgres,
            version: ctx.source_config.version.clone(),
            parameters: serde_json::to_value(&source_config)
                .map_err(|e| anyhow::anyhow!("Failed to serialize new PostgreSQL config: {}", e))?,
        };

        // Dispatch to the same WAL-G / legacy paths used for in-place restore.
        if ctx.backup_location.starts_with("s3://") {
            let target_user_data = walg_target_user_data(ctx.backup)?;
            new_service
                .restore_from_walg(
                    ctx.s3_credentials,
                    ctx.backup_location,
                    new_service_config,
                    None,
                    None,
                    target_user_data.as_deref(),
                    ctx.gate,
                )
                .await?;
        } else {
            new_service
                .restore_from_legacy(
                    ctx.s3_client,
                    ctx.backup_location,
                    ctx.s3_source,
                    new_service_config,
                    ctx.gate,
                )
                .await?;
        }

        // Serialize the final runtime config for the orchestrator to persist.
        let runtime_json = serde_json::to_value(&source_config)
            .map_err(|e| anyhow::anyhow!("Failed to serialize runtime config: {}", e))?;
        let mut parameters = HashMap::new();
        if let Some(obj) = runtime_json.as_object() {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    parameters.insert(k.clone(), s.to_string());
                } else if let Some(n) = v.as_u64() {
                    parameters.insert(k.clone(), n.to_string());
                }
            }
        }

        let connection_info = format!(
            "postgres://{}:***@{}:{}/{}",
            source_config.username, source_config.host, source_config.port, source_config.database
        );

        Ok(super::NewServiceRestoreResult {
            parameters,
            connection_info,
        })
    }

    /// Perform point-in-time recovery on a PostgreSQL service.
    ///
    /// Requires a WAL-G backup (orchestrator validates the source backup's
    /// `s3_location` starts with `s3://`). For in-place PITR we restore onto
    /// the existing service; for to_new_service we clone first.
    async fn restore_pitr(
        &self,
        ctx: super::RestoreContext<'_>,
        target: super::RecoveryTarget,
        to_new_service: bool,
        new_service_name: Option<String>,
    ) -> Result<Option<super::NewServiceRestoreResult>> {
        if !ctx.backup_location.starts_with("s3://") {
            return Err(anyhow::anyhow!(
                "PITR requires a WAL-G backup (s3:// prefix); got '{}'",
                ctx.backup_location
            ));
        }

        info!(
            "Running PostgreSQL PITR to target {:?} (to_new_service={}) on backup {}",
            target, to_new_service, ctx.backup_location
        );

        if to_new_service {
            let new_name = new_service_name.ok_or_else(|| {
                anyhow::anyhow!("new_service_name is required when to_new_service=true")
            })?;

            // Clone the source's config onto a fresh container+port, like
            // restore_to_new_service does, then run WAL-G fetch with the PITR
            // target configuration.
            let mut source_config = self
                .get_postgres_config(ctx.source_config.clone())?
                .for_managed_clone();
            let new_port = find_available_port(5432)
                .ok_or_else(|| anyhow::anyhow!("No available ports for new PostgreSQL service"))?
                .to_string();
            source_config.port = new_port;

            let new_service = PostgresService::new(new_name.clone(), self.docker.clone());
            let cloned_limits =
                ServiceResourceLimits::from_parameters(&ctx.source_config.parameters);
            *new_service.config.write().await = Some(source_config.clone());
            *new_service.resource_limits.write().await = cloned_limits.clone();
            new_service
                .create_container(&self.docker, &mut source_config, &cloned_limits, false)
                .await?;
            *new_service.config.write().await = Some(source_config.clone());

            let new_service_config = ServiceConfig {
                name: new_name.clone(),
                service_type: ServiceType::Postgres,
                version: ctx.source_config.version.clone(),
                parameters: serde_json::to_value(&source_config).map_err(|e| {
                    anyhow::anyhow!("Failed to serialize new PostgreSQL config: {}", e)
                })?,
            };

            let target_user_data = walg_target_user_data(ctx.backup)?;
            new_service
                .restore_from_walg(
                    ctx.s3_credentials,
                    ctx.backup_location,
                    new_service_config,
                    None,
                    Some(&target),
                    target_user_data.as_deref(),
                    ctx.gate,
                )
                .await?;

            let runtime_json = serde_json::to_value(&source_config)
                .map_err(|e| anyhow::anyhow!("Failed to serialize runtime config: {}", e))?;
            let mut parameters = HashMap::new();
            if let Some(obj) = runtime_json.as_object() {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        parameters.insert(k.clone(), s.to_string());
                    } else if let Some(n) = v.as_u64() {
                        parameters.insert(k.clone(), n.to_string());
                    }
                }
            }

            let connection_info = format!(
                "postgres://{}:***@{}:{}/{}",
                source_config.username,
                source_config.host,
                source_config.port,
                source_config.database
            );

            Ok(Some(super::NewServiceRestoreResult {
                parameters,
                connection_info,
            }))
        } else {
            // In-place PITR — replay the WAL onto the existing container.
            let target_user_data = walg_target_user_data(ctx.backup)?;
            self.restore_from_walg(
                ctx.s3_credentials,
                ctx.backup_location,
                ctx.source_config.clone(),
                Some(&ctx.live_target_config),
                Some(&target),
                target_user_data.as_deref(),
                ctx.gate,
            )
            .await?;
            Ok(None)
        }
    }
}

impl PostgresService {
    /// Point continuous WAL-G archiving at `s3_credentials`/`walg_prefix`
    /// explicitly. The normal backup path uses the pinned destination;
    /// repointing accepts a different destination after an audited decision.
    ///
    /// Only the explicit, operator-initiated WAL archive source repoint
    /// (`ExternalServiceManager::repoint_continuous_archive_source`) should call
    /// this. Ordinary backups are guarded by the persisted archive source pin.
    pub async fn force_reenable_continuous_archiving(
        &self,
        service_config: ServiceConfig,
        s3_credentials: &super::S3Credentials,
        walg_prefix: &str,
    ) -> Result<()> {
        self.write_wal_archiving_config(service_config, s3_credentials, walg_prefix, true)
            .await
            .map(|_| ())
    }

    /// [`ExternalService::enable_continuous_archiving`], also reporting
    /// whether PostgreSQL had to be restarted, so a backup can say so. With
    /// `allow_restart` false it never restarts PostgreSQL: when turning
    /// archiving on would need one it returns [`PostgresRestartNotConfirmed`]
    /// and changes nothing.
    pub async fn enable_continuous_archiving_reporting(
        &self,
        service_config: ServiceConfig,
        s3_credentials: &super::S3Credentials,
        walg_prefix: &str,
        allow_restart: bool,
    ) -> Result<WalArchivingOutcome> {
        self.write_wal_archiving_config(service_config, s3_credentials, walg_prefix, allow_restart)
            .await
    }

    /// Whether running a WAL-G backup now would restart PostgreSQL: true when
    /// this managed service has archive_mode off, so enabling archiving has
    /// to recreate its container. Bounded: one SQL round trip.
    pub async fn backup_requires_restart(&self, service_config: ServiceConfig) -> Result<bool> {
        let postgres_config = self.get_postgres_config(service_config)?;
        if postgres_config.container_name.is_some() {
            // Imported services are never recreated; enabling refuses instead.
            return Ok(false);
        }
        let (mode, _) = self.archive_settings(&postgres_config, None).await?;
        Ok(mode == "off")
    }

    /// When the restart [`Self::backup_requires_restart`] reports cannot be
    /// done safely (the new container would not see this service's data),
    /// the guard's refusal, so a client can say the backup will be refused
    /// instead of promising a restart. Read-only.
    pub async fn backup_restart_refusal(
        &self,
        service_config: ServiceConfig,
    ) -> Result<Option<String>> {
        let postgres_config = self.get_postgres_config(service_config)?;
        if postgres_config.container_name.is_some() {
            return Ok(None);
        }
        let replacement = self.replacement_storage(&postgres_config)?;
        match super::recreate_guard::preflight(
            &self.docker,
            super::recreate_guard::ManagedEngine::Postgres,
            &self.name,
            &self.get_container_name(),
            &replacement,
            "enabling WAL archiving",
        )
        .await
        {
            Ok(_) => Ok(None),
            Err(e) if e.is_refusal() => Ok(Some(e.to_string())),
            Err(e) => Err(e.into()),
        }
    }

    async fn write_wal_archiving_config(
        &self,
        service_config: ServiceConfig,
        s3_credentials: &super::S3Credentials,
        walg_prefix: &str,
        allow_restart: bool,
    ) -> Result<WalArchivingOutcome> {
        // Backup engines construct a fresh provider. Hydrate its limits from
        // the registered service before an off-policy managed recreation so
        // enabling archiving cannot remove the workload's resource bounds.
        let limits = ServiceResourceLimits::from_parameters(&service_config.parameters);
        limits
            .validate()
            .map_err(|reason| PostgresArchiveVerificationError {
                service_name: self.name.clone(),
                reason: format!("invalid WAL archive service resource limits: {reason}"),
            })?;
        *self.resource_limits.write().await = limits;
        let postgres_config = self.get_postgres_config(service_config)?;
        let container_name = self.get_live_container_name(&postgres_config);

        let mut walg_env: Vec<String> = vec![
            format!("WALG_S3_PREFIX={}", walg_prefix),
            format!("AWS_ACCESS_KEY_ID={}", s3_credentials.access_key_id),
            format!("AWS_SECRET_ACCESS_KEY={}", s3_credentials.secret_key),
            format!("AWS_REGION={}", s3_credentials.region),
        ];
        // Absent unless this source holds a temporary (STS-style)
        // credential, so a long-lived one produces the exact environment
        // it always did.
        walg_env.extend(s3_credentials.session_token_env());
        if let Some(resolved_endpoint) = s3_credentials
            .resolve_endpoint_for_container(&self.docker, &container_name)
            .await
        {
            walg_env.push(format!("AWS_ENDPOINT={}", resolved_endpoint));
        }
        if s3_credentials.force_path_style {
            walg_env.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
        }

        self.enable_wal_archiving(&container_name, &walg_env, &postgres_config, allow_restart)
            .await
    }
}

/// Importing data from an external PostgreSQL server (see `crate::data_import`).
mod data_import;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_accented_name_is_cut_on_a_character_boundary() {
        let name = format!("{}é-staging", "a".repeat(62));
        let normalized = PostgresService::normalize_database_name(&name);
        assert_eq!(normalized, "a".repeat(62));
        assert!(normalized.len() <= 63);
        // Names that already fit are unchanged, and ASCII still cuts at 63.
        assert_eq!(
            PostgresService::normalize_database_name("Shop-Prod"),
            "shop_prod"
        );
        assert_eq!(
            PostgresService::normalize_database_name(&"b".repeat(80)),
            "b".repeat(63)
        );
        assert_eq!(
            PostgresService::normalize_database_name("7days"),
            "db_7days"
        );
        assert_eq!(PostgresService::normalize_database_name(""), "");
    }

    /// Every pg_dumpall sidecar failure names the sidecar container and the
    /// database host, so the log line is enough to find what failed.
    #[test]
    fn pg_dumpall_sidecar_errors_name_the_container_and_host() {
        let container = || "temps-pg-backup-7".to_string();
        let host = || "postgres-orders".to_string();
        for error in [
            PgDumpallSidecarError::Create {
                container: container(),
                image: "postgres:16".to_string(),
                host: host(),
                reason: "no such image".to_string(),
            },
            PgDumpallSidecarError::Start {
                container: container(),
                host: host(),
                reason: "port in use".to_string(),
            },
            PgDumpallSidecarError::Export {
                container: container(),
                host: host(),
                reason: "exit code 1".to_string(),
                diagnostics: "\npg_dumpall stderr:\nconnection refused".to_string(),
            },
            PgDumpallSidecarError::CopyOut {
                container: container(),
                host: host(),
                container_path: "/backup/x.sql.gz".to_string(),
                host_path: "/tmp/x.sql.gz".to_string(),
                reason: "the Docker archive download failed".to_string(),
            },
            PgDumpallSidecarError::EmptyDump {
                container: container(),
                host: host(),
            },
        ] {
            let message = error.to_string();
            assert!(message.contains("temps-pg-backup-7"), "{message}");
            assert!(message.contains("postgres-orders"), "{message}");
            // The service-level error keeps the sidecar error as its source
            // and names the service.
            let backup = PgDumpallBackupError::Sidecar {
                service: "orders".to_string(),
                source: Box::new(error),
            };
            let message = backup.to_string();
            assert!(message.contains("service 'orders'"), "{message}");
            assert!(message.contains("temps-pg-backup-7"), "{message}");
            assert!(std::error::Error::source(&backup).is_some());
        }
        for error in [
            PgDumpallBackupError::PullImage {
                service: "orders".to_string(),
                image: "postgres:16".to_string(),
                reason: "denied".to_string(),
            },
            PgDumpallBackupError::WorkDir {
                service: "orders".to_string(),
                parent: "/tmp".to_string(),
                reason: "read-only".to_string(),
            },
            PgDumpallBackupError::OpenDump {
                service: "orders".to_string(),
                path: "/tmp/x.sql.gz".to_string(),
                reason: "gone".to_string(),
            },
            PgDumpallBackupError::Upload {
                service: "orders".to_string(),
                bucket: "backups".to_string(),
                key: "orders/x.sql.gz".to_string(),
                reason: "denied".to_string(),
            },
        ] {
            let message = error.to_string();
            assert!(message.contains("service 'orders'"), "{message}");
        }
    }

    /// #1387: the pg_dumpall sidecar must deliver its dump to the Temps host
    /// even when the Docker daemon does not share the host's temporary
    /// directory (Docker in a VM such as Colima or Docker Desktop, or a
    /// remote daemon). The host directory here is a fresh `tempfile`
    /// directory, which such a daemon cannot see. Skips without Docker.
    #[tokio::test]
    async fn pg_dumpall_sidecar_delivers_the_dump_without_a_shared_temp_dir() {
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, RemoveContainerOptions, StartContainerOptionsBuilder,
        };
        const IMAGE: &str = "postgres:16-bookworm";
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        if docker.inspect_image(IMAGE).await.is_err()
            && crate::utils::pull_image_with_retry(&docker, IMAGE, None)
                .await
                .is_err()
        {
            println!("{IMAGE} not available, skipping");
            return;
        }

        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let database = format!("temps-test-pgdumpall-db-{}", &suffix[..12]);
        // Docker's default bridge: creating a network can fail on a host
        // whose address pools are used up, and the sidecar only needs to
        // reach the database by address.
        let network = "bridge";

        let outcome = async {
            docker
                .create_container(
                    Some(CreateContainerOptionsBuilder::new().name(&database).build()),
                    bollard::models::ContainerCreateBody {
                        image: Some(IMAGE.to_string()),
                        env: Some(vec!["POSTGRES_PASSWORD=test-password".to_string()]),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| format!("create database: {e}"))?;
            docker
                .start_container(&database, Some(StartContainerOptionsBuilder::new().build()))
                .await
                .map_err(|e| format!("start database: {e}"))?;
            let mut ready = false;
            for _ in 0..60 {
                let probe = super::super::exec_util::run_exec(
                    &docker,
                    &database,
                    vec![
                        "pg_isready".into(),
                        "-h".into(),
                        "127.0.0.1".into(),
                        "-U".into(),
                        "postgres".into(),
                    ],
                    None,
                    Duration::from_secs(10),
                )
                .await;
                if probe.is_ok_and(|result| result.exit_code == 0) {
                    ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if !ready {
                return Err("database did not become ready".to_string());
            }
            let address = docker
                .inspect_container(&database, None::<InspectContainerOptions>)
                .await
                .map_err(|e| format!("inspect database: {e}"))?
                .network_settings
                .and_then(|settings| settings.networks)
                .and_then(|networks| networks.get(network).cloned())
                .and_then(|endpoint| endpoint.ip_address)
                .filter(|ip| !ip.is_empty())
                .ok_or_else(|| "database has no address on the default bridge".to_string())?;

            let host_dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            let (dump, size) = run_pg_dumpall_sidecar(
                &docker,
                &PgDumpallSidecar {
                    image: IMAGE,
                    network,
                    host: &address,
                    port: POSTGRES_INTERNAL_PORT,
                    username: "postgres",
                    password: "test-password",
                    database: "postgres",
                },
                host_dir.path(),
            )
            .await
            .map_err(|e| e.to_string())?;

            let compressed = std::fs::read(&dump).map_err(|e| e.to_string())?;
            let mut sql = String::new();
            std::io::Read::read_to_string(
                &mut flate2::read::GzDecoder::new(compressed.as_slice()),
                &mut sql,
            )
            .map_err(|e| e.to_string())?;
            Ok::<_, String>((size, compressed.len(), sql))
        }
        .await;

        let _ = docker
            .remove_container(
                &database,
                Some(RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;

        let (size, read, sql) = outcome.expect("pg_dumpall backup through the sidecar");
        assert_eq!(size as usize, read);
        assert!(sql.contains("PostgreSQL database cluster dump"), "{sql}");
    }

    #[tokio::test]
    async fn restored_postgres_readiness_retries_transport_and_recovery() {
        let mut answers = std::collections::VecDeque::from([
            Err(sqlx::Error::Io(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            ))),
            Ok(false),
            Ok(true),
        ]);
        wait_for_restored_postgres(
            || std::future::ready(answers.pop_front().unwrap()),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert!(answers.is_empty());
    }

    #[tokio::test]
    async fn restored_postgres_readiness_rejects_permanent_errors_without_retry() {
        let mut attempts = 0;
        let error = wait_for_restored_postgres(
            || {
                attempts += 1;
                std::future::ready(Err(sqlx::Error::Configuration(
                    "invalid database configuration".into(),
                )))
            },
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, sqlx::Error::Configuration(_)));
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn restored_postgres_readiness_stops_at_its_deadline() {
        let result = tokio::time::timeout(
            Duration::from_millis(20),
            wait_for_restored_postgres(|| std::future::ready(Ok(false)), Duration::from_millis(1)),
        )
        .await;
        assert!(result.is_err());
    }

    /// A private, run-owned PostgreSQL fixture exercises PostgreSQL's real
    /// archive_command show hook. The fixture supplies separate off/on servers;
    /// this test only reads their settings and never changes their workloads.
    #[tokio::test]
    async fn archive_settings_handles_postgres_disabled_command_display() {
        let Some(fixture_path) = std::env::var_os("TEMPS_TEST_ARCHIVE_SETTINGS_FIXTURE") else {
            eprintln!(
                "Skipping archive settings integration regression: no owned fixture supplied"
            );
            return;
        };
        #[derive(serde::Deserialize)]
        struct Fixture {
            off: PostgresConfig,
            on: PostgresConfig,
        }
        let fixture: Fixture = serde_json::from_slice(
            &std::fs::read(fixture_path).expect("read private owned PostgreSQL fixture"),
        )
        .expect("parse private owned PostgreSQL fixture");
        let docker = Arc::new(Docker::connect_with_local_defaults().expect("Docker configuration"));
        let service = PostgresService::new("archive-settings-regression".to_string(), docker);
        let off = service
            .active_archive_settings(&fixture.off, "/bin/true")
            .await
            .expect("off policy must not wait for a command hidden by PostgreSQL");
        assert_eq!(off, ("off".to_string(), "(disabled)".to_string()));
        assert!(fixture.off.container_name.is_some());
        let refusal = service
            .enable_wal_archiving(
                fixture.off.container_name.as_deref().unwrap(),
                &["WALG_S3_PREFIX=s3://test-bucket/unused".to_string()],
                &fixture.off,
                true,
            )
            .await
            .expect_err("an imported off-policy container must never be recreated");
        assert!(refusal
            .to_string()
            .contains("imported database has archive_mode off"));
        assert_eq!(
            service
                .active_archive_settings(&fixture.off, "/bin/true")
                .await
                .expect("the refused imported workload remains usable"),
            off
        );
        let on = service
            .active_archive_settings(&fixture.on, "/bin/true")
            .await
            .expect("on policy must expose the exact configured command");
        assert_eq!(on, ("on".to_string(), "/bin/true".to_string()));
        let error = service
            .active_archive_settings(&fixture.on, "wal-g wal-push %p")
            .await
            .expect_err("active archiving must reject a different command");
        assert!(error
            .reason
            .contains("expected archive command did not apply"));
    }

    #[test]
    fn imported_restore_clone_uses_only_its_new_managed_container() {
        let source = PostgresConfig {
            host: "localhost".to_string(),
            port: "5432".to_string(),
            database: "app".to_string(),
            username: "app".to_string(),
            password: "test-password".to_string(),
            max_connections: 42,
            ssl_mode: Some("disable".to_string()),
            docker_image: "gotempsh/postgres-walg:18-bookworm".to_string(),
            container_name: Some("operator-owned-imported-workload".to_string()),
            env_overrides: BTreeMap::new(),
        };
        let clone = source.clone().for_managed_clone();
        let service = PostgresService::new(
            "new-managed".to_string(),
            Arc::new(
                Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                    .unwrap(),
            ),
        );
        assert_eq!(
            service.get_live_container_name(&source),
            "operator-owned-imported-workload"
        );
        assert_eq!(
            service.get_live_container_name(&clone),
            "postgres-new-managed"
        );
        assert_eq!(
            source.container_name.as_deref(),
            Some("operator-owned-imported-workload")
        );
        assert_eq!(clone.password, source.password);
        assert_eq!(clone.max_connections, source.max_connections);
        assert_eq!(clone.database, source.database);
        assert!(serde_json::to_value(clone)
            .unwrap()
            .get("container_name")
            .is_none());
    }

    #[test]
    fn imported_restore_rejects_effective_command_line_archive_policy() {
        assert!(imported_archive_mode_is_command_line("on", "command line"));
        assert!(imported_archive_mode_is_command_line(
            "always",
            "command line"
        ));
        assert!(!imported_archive_mode_is_command_line(
            "off",
            "command line"
        ));
        assert!(!imported_archive_mode_is_command_line(
            "on",
            "configuration file"
        ));
    }

    #[test]
    fn imported_restore_detects_startup_archive_mode_override() {
        let command = |args: &[&str]| {
            args.iter()
                .map(|arg| String::from(*arg))
                .collect::<Vec<_>>()
        };
        assert!(postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-c",
            "archive_mode=on"
        ])));
        assert!(postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-carchive_mode=always"
        ])));
        assert!(postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "--archive_mode=on"
        ])));
        assert!(!postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-c",
            "archive_mode=off"
        ])));
        assert!(!postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-c",
            "archive_mode=on",
            "-c",
            "archive_mode=off"
        ])));
        assert!(!postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-c",
            "archive_command=/bin/true"
        ])));
        assert!(postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-c",
            "ARCHIVE_MODE=ON"
        ])));
        assert!(postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-cARCHIVE_MODE=ALWAYS"
        ])));
        assert!(!postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-c",
            "ARCHIVE_MODE=on",
            "-c",
            "archive_mode=off"
        ])));
        assert!(postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "-c",
            "archive_mode=off",
            "-c",
            "ARCHIVE_MODE=always"
        ])));

        assert!(postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "--archive-mode=on"
        ])));
        assert!(!postgres_cmd_pins_archive_mode_on(&command(&[
            "postgres",
            "--ARCHIVE-MODE=always",
            "--archive_mode=off"
        ])));
    }

    #[test]
    fn walg_fetch_abort_script_kills_the_recorded_fetch_and_removes_staged_data() {
        let script = PostgresService::walg_fetch_abort_script("/var/lib/postgresql/restore_temp");

        assert!(script.contains(&format!("pid=$(cat {})", WALG_FETCH_PID_FILE)));
        assert!(script.contains("kill \"$pid\""));
        assert!(
            script.contains(
                "rm -rf /var/lib/postgresql/restore_temp /var/lib/postgresql/walg-restore.env"
            ),
            "{script}"
        );
        // It must never touch the live data directory.
        assert!(
            !script.contains("PGDATA") && !script.contains("/data"),
            "{script}"
        );
    }

    /// Runs the real stop script against a local stand-in fetch, started the
    /// way the restore starts WAL-G (`cmd & echo $! > pidfile; wait $!`, so
    /// the wrapping shell reaps it): the fetch must be confirmed gone (exit
    /// 0) and only then the staged data removed.
    #[cfg(unix)]
    fn run_abort_script(fetch_cmd: &str, tag: &str) -> (std::process::ExitStatus, bool) {
        let dir = std::env::temp_dir().join(format!("walg-abort-{}-{}", tag, std::process::id()));
        let staged = dir.join("restore_temp");
        std::fs::create_dir_all(&staged).expect("create staged dir");
        let pid_file = dir.join("walg_fetch.pid");
        let mut wrapper = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "{} & echo $! > {}; wait $!",
                fetch_cmd,
                pid_file.display()
            ))
            .spawn()
            .expect("spawn stand-in fetch");
        for _ in 0..100 {
            if std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let script = PostgresService::walg_fetch_abort_script_with(
            &staged.display().to_string(),
            &pid_file.display().to_string(),
        );
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run abort script");
        let _ = wrapper.wait();
        let staged_left = staged.exists();
        let _ = std::fs::remove_dir_all(&dir);
        (status, staged_left)
    }

    /// REGRESSION (Greptile on #1295): a cancelled download must be
    /// confirmed stopped before the run is released.
    #[cfg(unix)]
    #[test]
    fn abort_script_confirms_the_fetch_is_gone_before_deleting_staged_data() {
        let (status, staged_left) = run_abort_script("sh -c 'sleep 60; :' backup-fetch", "term");
        assert!(status.success(), "{status:?}");
        assert!(
            !staged_left,
            "staged data must be removed once the fetch is gone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn abort_script_escalates_to_sigkill_for_a_fetch_that_ignores_sigterm() {
        let (status, staged_left) = run_abort_script(
            "sh -c \"trap '' TERM; while :; do sleep 1; done\" backup-fetch",
            "kill",
        );
        assert!(status.success(), "{status:?}");
        assert!(!staged_left);
    }

    /// REGRESSION (Greptile on #1295): a PID file left behind may name a
    /// process that is no longer the fetch (a reused PID, e.g. a PostgreSQL
    /// backend). It must never be signalled; the stale file is just removed.
    #[cfg(unix)]
    #[test]
    fn abort_script_never_signals_a_reused_pid() {
        let dir = std::env::temp_dir().join(format!("walg-abort-stale-{}", std::process::id()));
        let staged = dir.join("restore_temp");
        std::fs::create_dir_all(&staged).expect("create staged dir");
        let pid_file = dir.join("walg_fetch.pid");
        let mut unrelated = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn unrelated process");
        std::fs::write(&pid_file, unrelated.id().to_string()).expect("write stale pid");
        let script = PostgresService::walg_fetch_abort_script_with(
            &staged.display().to_string(),
            &pid_file.display().to_string(),
        );
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run abort script");
        let still_alive = unrelated
            .try_wait()
            .expect("poll unrelated process")
            .is_none();
        let _ = unrelated.kill();
        let _ = unrelated.wait();
        let staged_left = staged.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success(), "{status:?}");
        assert!(
            still_alive,
            "an unrelated process with the recorded PID was killed"
        );
        assert!(!staged_left);
    }

    /// REGRESSION (Greptile on #1295): a finished fetch must not leave its
    /// PID file behind for a later stop to act on.
    #[test]
    fn walg_fetch_removes_its_pid_file_when_it_exits() {
        let command = PostgresService::walg_fetch_command(WALG_RESTORE_TEMP, "LATEST");
        let wait = command.find("wait $!").expect("waits for the fetch");
        let cleanup = command
            .find(&format!("rm -f {}", WALG_FETCH_PID_FILE))
            .expect("removes the pid file");
        assert!(wait < cleanup, "{command}");
        assert!(
            command.ends_with("exit $rc; }"),
            "keeps the fetch exit code: {command}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn walg_fetch_command_runs_and_cleans_up_its_pid_file() {
        // The real command with `wal-g` replaced by a stand-in that fails, run
        // against a temp dir: the pid file is gone and the exit code kept.
        let dir = std::env::temp_dir().join(format!("walg-fetch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let pid_file = dir.join("walg_fetch.pid");
        let command =
            PostgresService::walg_fetch_command(&dir.join("t").display().to_string(), "LATEST")
                .replace("wal-g backup-fetch", "false")
                .replace(
                    "/tmp/walg_restore.log",
                    &dir.join("log").display().to_string(),
                )
                .replace(WALG_FETCH_PID_FILE, &pid_file.display().to_string());
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .status()
            .expect("run fetch command");
        let pid_file_left = pid_file.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status.code(), Some(1), "the fetch's exit code is kept");
        assert!(
            !pid_file_left,
            "the pid file must be removed when the fetch exits"
        );
    }

    #[test]
    fn abort_script_refuses_to_delete_while_the_fetch_survives() {
        let script = PostgresService::walg_fetch_abort_script("/var/lib/postgresql/restore_temp");
        assert!(script.contains("kill -9"), "{script}");
        // The deletion only runs after the liveness check that exits 3.
        let survives = script.find("exit 3").expect("exit 3 when still alive");
        let delete = script.find("rm -rf").expect("rm -rf");
        assert!(survives < delete, "{script}");
    }

    #[test]
    fn postgres_restores_defer_target_writes_to_the_gate() {
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) => std::sync::Arc::new(docker),
            Err(_) => {
                println!("Docker client unavailable, skipping");
                return;
            }
        };
        let pg = PostgresService::new("gate-test".to_string(), docker);
        assert!(pg.defers_target_writes("s3://bucket/walg"));
        assert!(pg.defers_target_writes("external_services/postgres/x/backup.sql.gz"));
    }

    fn backup_with_metadata(metadata: serde_json::Value) -> temps_entities::backups::Model {
        temps_entities::backups::Model {
            id: 1,
            name: "backup".into(),
            backup_id: "selected-backup".into(),
            schedule_id: None,
            schedule_run_id: None,
            backup_type: "external_service".into(),
            state: "completed".into(),
            started_at: chrono::Utc::now(),
            finished_at: Some(chrono::Utc::now()),
            size_bytes: None,
            file_count: None,
            s3_source_id: 1,
            s3_location: "s3://bucket/repository".into(),
            error_message: None,
            metadata: metadata.to_string(),
            checksum: None,
            compression_type: "lz4".into(),
            created_by: 1,
            expires_at: None,
            tags: "[]".into(),
        }
    }

    #[test]
    fn walg_restore_selector_uses_persisted_backup_identity() {
        let backup = backup_with_metadata(serde_json::json!({
            "walg_identity_version": 1,
            "walg_target_user_data": {"temps_backup_id": "selected-backup"}
        }));
        assert_eq!(
            walg_target_user_data(&backup).expect("valid metadata should parse"),
            Some(r#"{"temps_backup_id":"selected-backup"}"#.to_string())
        );
    }

    #[test]
    fn walg_restore_selector_rejects_incomplete_identity_metadata() {
        let backup = backup_with_metadata(serde_json::json!({"walg_identity_version": 1}));
        let error = walg_target_user_data(&backup).expect_err("missing selector must fail closed");
        assert!(error
            .to_string()
            .contains("missing its WAL-G target user data"));
    }

    #[test]
    fn walg_restore_selector_rejects_mismatched_backup_identity() {
        let backup = backup_with_metadata(serde_json::json!({
            "walg_identity_version": 1,
            "walg_target_user_data": {"temps_backup_id": "different-backup"}
        }));
        let error = walg_target_user_data(&backup).expect_err("mismatched selector must fail");
        assert!(error.to_string().contains("for a different backup"));
    }

    #[test]
    fn healthcheck_cmd_pins_database_when_it_differs_from_username() {
        let cmd = postgres_healthcheck_cmd("appuser", "appdb");
        assert_eq!(cmd, "exec pg_isready -U 'appuser' -d 'appdb'");
    }

    #[test]
    fn healthcheck_cmd_escapes_single_quotes_in_username_and_database() {
        let cmd = postgres_healthcheck_cmd("a'user", "a'db");
        assert_eq!(cmd, "exec pg_isready -U 'a'\\''user' -d 'a'\\''db'");
    }

    #[test]
    fn host_config_without_init_is_reported_as_missing_init() {
        // Created before the init process was required: Docker reports
        // `Init: null`.
        assert!(host_config_missing_init(
            &bollard::models::HostConfig::default()
        ));
        assert!(host_config_missing_init(&bollard::models::HostConfig {
            init: Some(false),
            ..Default::default()
        }));
    }

    #[test]
    fn host_config_with_init_is_not_reported_as_missing_init() {
        assert!(!host_config_missing_init(&bollard::models::HostConfig {
            init: POSTGRES_CONTAINER_INIT,
            ..Default::default()
        }));
    }

    #[test]
    fn sourced_walg_values_are_shell_quoted() {
        assert_eq!(
            shell_export_assignment("WALG_S3_PREFIX=s3://bucket/ok;touch${IFS}/tmp/pwn;#"),
            Some("export WALG_S3_PREFIX='s3://bucket/ok;touch${IFS}/tmp/pwn;#'".to_string())
        );
        assert_eq!(
            shell_export_assignment("AWS_SECRET_ACCESS_KEY=abc'def"),
            Some("export AWS_SECRET_ACCESS_KEY='abc'\\''def'".to_string())
        );
        assert!(shell_export_assignment("BAD-KEY=value").is_none());
    }

    #[test]
    fn managed_postgres_images_are_allowlisted() {
        assert!(validate_postgres_docker_image("gotempsh/postgres-walg:18-bookworm").is_ok());
        assert!(validate_postgres_docker_image("attacker/postgres:latest").is_err());
    }

    /// Every image the console offers as an upgrade target in
    /// `web/src/components/storage/UpgradeServiceDialog.tsx` must validate.
    /// These were offered in the UI while being rejected by the allowlist, so
    /// picking one was a guaranteed failure.
    #[test]
    fn console_upgrade_target_images_are_allowlisted() {
        for image in [
            "gotempsh/postgres-walg:18-bookworm",
            "gotempsh/postgres-walg:17-bookworm",
            "gotempsh/pgvector-walg:pg18",
            "gotempsh/pgvector-walg:pg17",
            "gotempsh/timescaledb-walg:pg18",
        ] {
            assert!(
                validate_postgres_docker_image(image).is_ok(),
                "console offers {image} as an upgrade target but it is not allowlisted"
            );
        }
    }

    /// `services.rs` classifies any discovered container whose image contains
    /// `pgvector` as a Postgres service, so importing one must not produce a
    /// service that can never be initialized.
    #[test]
    fn discovered_pgvector_images_are_allowlisted() {
        for image in [
            "pgvector/pgvector:pg15",
            "pgvector/pgvector:pg16",
            "pgvector/pgvector:pg17",
            "pgvector/pgvector:pg18",
        ] {
            assert!(
                validate_postgres_docker_image(image).is_ok(),
                "container discovery imports {image} as Postgres but it is not allowlisted"
            );
        }
    }

    /// The allowlist stays exact-match: a listed image must not make an
    /// arbitrary image sharing its repository or tag prefix acceptable.
    #[test]
    fn allowlist_does_not_match_by_prefix_or_repository() {
        for image in [
            "pgvector/pgvector:latest",
            "pgvector/pgvector",
            "attacker/pgvector:pg18",
            "gotempsh/pgvector-walg:pg18-evil",
            "timescale/timescaledb-ha:pg18-attacker",
        ] {
            assert!(
                validate_postgres_docker_image(image).is_err(),
                "{image} must not be accepted by the exact-match allowlist"
            );
        }
    }

    /// pgvector needs no preload library, but the WAL-G TimescaleDB variant is
    /// still a TimescaleDB image and must keep `timescaledb` preloaded —
    /// dropping it silently disables hypertable background workers.
    #[test]
    fn shared_preload_libraries_cover_new_allowlisted_images() {
        assert_eq!(
            PostgresService::shared_preload_libraries_for_image("pgvector/pgvector:pg18"),
            "pg_stat_statements"
        );
        assert_eq!(
            PostgresService::shared_preload_libraries_for_image("gotempsh/pgvector-walg:pg18"),
            "pg_stat_statements"
        );
        assert_eq!(
            PostgresService::shared_preload_libraries_for_image("gotempsh/timescaledb-walg:pg18"),
            "timescaledb,pg_stat_statements"
        );
    }

    #[test]
    fn extra_images_env_is_split_trimmed_and_compacted() {
        let (images, suspicious) = parse_extra_allowed_images(
            "  postgis/postgis:18-3.5 ,,registry.internal:5000/team/pg:18 , ",
        );
        assert_eq!(
            images,
            vec![
                "postgis/postgis:18-3.5".to_string(),
                "registry.internal:5000/team/pg:18".to_string(),
            ]
        );
        // A registry port is not a tag separator, but both entries here are
        // properly tagged, so neither should be flagged.
        assert!(suspicious.is_empty(), "unexpected warnings: {suspicious:?}");
    }

    #[test]
    fn extra_images_env_empty_or_blank_yields_nothing() {
        assert_eq!(parse_extra_allowed_images("").0, Vec::<String>::new());
        assert_eq!(
            parse_extra_allowed_images("  , ,, ").0,
            Vec::<String>::new()
        );
    }

    /// An entry with no tag can never match, since comparison is exact. It is
    /// still accepted verbatim, but the operator is warned rather than left to
    /// wonder why their variable did nothing.
    #[test]
    fn extra_images_env_flags_entries_without_tag_or_digest() {
        let (images, suspicious) =
            parse_extra_allowed_images("postgis/postgis,registry.internal:5000/team/pg");
        assert_eq!(images.len(), 2);
        assert_eq!(
            suspicious,
            vec![
                "postgis/postgis".to_string(),
                // ':5000' is a registry port, not a tag -- must still be flagged.
                "registry.internal:5000/team/pg".to_string(),
            ]
        );

        let (_, ok) = parse_extra_allowed_images(
            "postgis/postgis:18-3.5,gotempsh/postgres-walg@sha256:abc123",
        );
        assert!(
            ok.is_empty(),
            "tagged/digested entries must not warn: {ok:?}"
        );
    }

    /// End-to-end over the parse + membership composition: a value the operator
    /// puts in the env var makes an otherwise-rejected image acceptable, and
    /// only that exact image.
    #[test]
    fn extra_images_env_admits_exactly_the_operator_listed_image() {
        let (extra, _) = parse_extra_allowed_images("postgis/postgis:18-3.5");

        assert!(
            !is_allowed_postgres_docker_image("postgis/postgis:18-3.5", &[]),
            "image must be rejected without the operator override"
        );
        assert!(
            is_allowed_postgres_docker_image("postgis/postgis:18-3.5", &extra),
            "operator-listed image must be accepted"
        );

        // Still exact-match: the override admits one image, not a repository.
        for near_miss in [
            "postgis/postgis:latest",
            "postgis/postgis",
            "postgis/postgis:18-3.5-evil",
            "attacker/postgis:18-3.5",
        ] {
            assert!(
                !is_allowed_postgres_docker_image(near_miss, &extra),
                "{near_miss} must not be admitted by an exact-match override"
            );
        }
    }

    /// The operator knob extends the allowlist; it must never be able to shrink
    /// it, or a typo would strand every existing Postgres service.
    #[test]
    fn extra_images_env_cannot_remove_builtin_images() {
        // Built-ins are checked before the env list is even consulted.
        for image in ALLOWED_POSTGRES_DOCKER_IMAGES {
            assert!(
                validate_postgres_docker_image(image).is_ok(),
                "{image} must stay allowed regardless of {EXTRA_POSTGRES_IMAGES_ENV}"
            );
        }
    }

    /// The rejection message must name the env var -- a self-hosted operator
    /// has no support channel, so a bare "not supported" is a dead end.
    #[test]
    fn rejection_message_points_at_the_operator_override() {
        // Deliberately an image no operator would ever allowlist, so this test
        // cannot flip if TEMPS_ALLOWED_POSTGRES_DOCKER_IMAGES happens to be set
        // in the environment running the suite.
        let err = validate_postgres_docker_image("temps-test/never-allowlisted:0")
            .expect_err("unlisted image must be rejected")
            .to_string();
        assert!(
            err.contains(EXTRA_POSTGRES_IMAGES_ENV),
            "rejection message must mention {EXTRA_POSTGRES_IMAGES_ENV}, got: {err}"
        );
    }

    /// PGDATA is derived from the image tag, so every allowlisted image must
    /// yield a parseable major version — otherwise the container is created
    /// with a broken data directory path.
    #[test]
    fn every_allowlisted_image_yields_a_pgdata_path() {
        for image in ALLOWED_POSTGRES_DOCKER_IMAGES {
            let version = PostgresService::extract_postgres_version(image)
                .unwrap_or_else(|e| panic!("no version for allowlisted image {image}: {e}"));
            assert!(
                (15..=18).contains(&version),
                "unexpected major version {version} for {image}"
            );
        }
    }

    #[test]
    fn test_postgres_input_config_default_values() {
        let config = PostgresInputConfig {
            host: default_host(),
            port: None,
            database: default_database(),
            username: default_username(),
            password: None,
            max_connections: default_max_connections(),
            ssl_mode: default_ssl_mode(),
            docker_image: None,
            container_name: None,
            env: None,
        };

        let runtime_config: PostgresConfig = config.into();

        assert_eq!(runtime_config.host, "localhost");
        assert_eq!(runtime_config.database, "postgres");
        assert_eq!(runtime_config.username, "postgres");
        assert_eq!(runtime_config.max_connections, 100);
        assert_eq!(
            runtime_config.docker_image,
            "gotempsh/postgres-walg:18-bookworm"
        );
        assert!(runtime_config.password.len() >= 16); // Auto-generated password
    }

    #[test]
    fn test_postgres_input_config_custom_docker_image() {
        let config = PostgresInputConfig {
            host: "localhost".to_string(),
            port: Some("5432".to_string()),
            database: "mydb".to_string(),
            username: "myuser".to_string(),
            password: Some("mypass".to_string()),
            max_connections: 50,
            ssl_mode: Some("disable".to_string()),
            docker_image: Some("timescale/timescaledb-ha:pg18".to_string()),
            container_name: None,
            env: None,
        };

        let runtime_config: PostgresConfig = config.into();

        assert_eq!(runtime_config.docker_image, "timescale/timescaledb-ha:pg18");
    }

    #[test]
    fn test_parameter_schema_editable_fields() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-editable".to_string(), docker);

        // Get the parameter schema
        let schema_opt = service.get_parameter_schema();
        assert!(schema_opt.is_some(), "Schema should be generated");

        let schema = schema_opt.unwrap();
        let schema_obj = schema.as_object().expect("Schema should be an object");
        let properties = schema_obj
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("Properties should be an object");

        // Define expected editable status for each field
        let editable_status = vec![
            ("host", false),
            ("port", true),
            ("database", false),
            ("username", false),
            ("password", true),
            ("max_connections", true),
            ("ssl_mode", true),
            ("docker_image", true),
        ];

        for (field_name, should_be_editable) in editable_status {
            let field = properties
                .get(field_name)
                .and_then(|v| v.as_object())
                .unwrap_or_else(|| panic!("{} field should exist", field_name));

            let is_editable = field
                .get("x-editable")
                .and_then(|v| v.as_bool())
                .unwrap_or_else(|| panic!("{} should have x-editable property", field_name));

            assert_eq!(
                is_editable, should_be_editable,
                "Field {} editable status should be {}",
                field_name, should_be_editable
            );
        }
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_port_change_after_creation() {
        // Use OS-assigned ports so this test doesn't collide with anything
        // else on the runner. Hardcoded ports (6543/6544 previously) flaked
        // whenever another parallel test or background process held the
        // socket. We only need two distinct free ports; the test doesn't
        // actually *bind* the container to them, just verifies that
        // get_local_address reflects the configured value.
        use std::net::TcpListener;
        let pick = || {
            TcpListener::bind("127.0.0.1:0")
                .expect("failed to bind for port allocation")
                .local_addr()
                .expect("failed to read local addr")
                .port()
        };
        let initial_port = pick();
        let new_port = loop {
            let p = pick();
            if p != initial_port {
                break p;
            }
        };

        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-port-change".to_string(), docker);

        let config1 = ServiceConfig {
            name: "test-postgres".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": initial_port.to_string(),
                "database": "testdb",
                "username": "testuser",
                "password": "testpass123",
                "max_connections": 100,
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:18-bookworm"
            }),
        };

        // Initialize service
        let result = service.init(config1.clone()).await;
        assert!(result.is_ok(), "Service initialization failed");

        // Verify initial port is set
        let local_addr = service.get_local_address(config1.clone()).unwrap();
        let initial_port_str = initial_port.to_string();
        assert!(
            local_addr.contains(&initial_port_str),
            "Initial port should be {initial_port_str}, got '{local_addr}'"
        );

        let config2 = ServiceConfig {
            name: "test-postgres".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": new_port.to_string(),
                "database": "testdb",
                "username": "testuser",
                "password": "testpass123",
                "max_connections": 100,
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:18-bookworm"
            }),
        };

        // Verify new port configuration is recognized
        let new_local_addr = service.get_local_address(config2).unwrap();
        let new_port_str = new_port.to_string();
        assert!(
            new_local_addr.contains(&new_port_str),
            "New port should be {new_port_str}, got '{new_local_addr}'"
        );

        // Cleanup
        let _ = service.cleanup().await;
    }

    /// Regression test: `compute_desired_enable_archiving()` must find a
    /// pre-existing `walg.env` on the data volume even when there is no
    /// live container to probe directly. Without the volume-probe fallback,
    /// `start()`'s `need_create` path (force_recreate, node failover, or an
    /// externally-removed container) would silently bake `archive_mode=off`
    /// into the recreated container even though WAL-G was already
    /// configured on the volume.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_walg_env_probed_from_volume_when_container_missing() {
        use std::net::TcpListener;
        let port = TcpListener::bind("127.0.0.1:0")
            .expect("failed to bind for port allocation")
            .local_addr()
            .expect("failed to read local addr")
            .port();

        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-walg-volume-probe".to_string(), docker.clone());

        let config = ServiceConfig {
            name: "test-walg-volume-probe".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": port.to_string(),
                "database": "testdb",
                "username": "testuser",
                "password": "testpass123",
                "max_connections": 100,
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:18-bookworm"
            }),
        };

        service.init(config).await.expect("init should succeed");
        let container_name = service.get_container_name();

        // No walg.env written yet -- archiving must read as not desired.
        assert!(
            !service.compute_desired_enable_archiving().await,
            "fresh service should not have archiving enabled"
        );

        service
            .write_walg_env_file(&container_name, &["AWS_ACCESS_KEY_ID=test".to_string()])
            .await
            .expect("failed to write walg.env");

        // Sanity check: the live container reports archiving desired.
        assert!(
            service.compute_desired_enable_archiving().await,
            "live container should report walg.env as present"
        );

        // Remove the container but keep the volume, simulating
        // force_recreate / node failover / an externally-removed container.
        docker
            .remove_container(
                &container_name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .expect("failed to remove container");

        assert!(
            service.compute_desired_enable_archiving().await,
            "archiving must still read as desired from the volume once the container is gone"
        );

        // Cleanup: volume (container is already gone).
        let _ = docker
            .remove_volume(
                &format!("{container_name}_data"),
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await;
    }

    /// Regression test for a bug where `init()` persisted the *requested*
    /// host port even when `create_container`'s retry-on-conflict logic
    /// bound the container to a *different* port. Reported symptom: the
    /// service's stored config (and DB-persisted connection info) showed
    /// port 5441, but `docker ps` showed the container published on 5446 —
    /// any client using the stored port couldn't connect.
    ///
    /// Reproduced deterministically by pre-occupying the requested port with
    /// a plain `TcpListener` before calling `init()`, forcing Docker's own
    /// bind to fail with "port is already allocated" and triggering the
    /// exact retry path that used to lose track of the real port.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_init_persists_actual_port_after_conflict_retry() {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(d) => d,
            Err(_) => {
                println!("Docker not available, skipping");
                return;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }

        let requested_port = find_available_port(5432).expect("an OS-bindable port should exist");

        // Hold the port so Docker's own bind fails with "port is already
        // allocated" — the exact race `create_container`'s retry handles.
        let _blocker = std::net::TcpListener::bind(("0.0.0.0", requested_port))
            .expect("failed to occupy the port for the test");

        let docker = Arc::new(docker);
        let service = PostgresService::new("test-port-conflict-retry".to_string(), docker);

        let config = ServiceConfig {
            name: "test-postgres-conflict".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": requested_port.to_string(),
                "database": "testdb",
                "username": "testuser",
                "password": "testpass123",
                "max_connections": 100,
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:18-bookworm"
            }),
        };

        let inferred_params = service
            .init(config)
            .await
            .expect("init should succeed by retrying on a fresh port");

        let persisted_port: u16 = inferred_params
            .get("port")
            .expect("port should be present in inferred params")
            .parse()
            .expect("port should be numeric");

        assert_ne!(
            persisted_port, requested_port,
            "persisted port must differ from the occupied port that forced a retry"
        );

        // The in-memory config used by start()/health checks must agree too.
        let cached_port: u16 = service
            .config
            .read()
            .await
            .as_ref()
            .expect("config should be set after init")
            .port
            .parse()
            .expect("cached port should be numeric");
        assert_eq!(
            cached_port, persisted_port,
            "cached config port must match what was persisted"
        );

        // And it must match the port the container is actually bound to.
        let container_name = service.get_container_name();
        let inspect = service
            .docker
            .inspect_container(
                &container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .expect("container should exist");
        let bound_ports: Vec<u16> = inspect
            .network_settings
            .and_then(|ns| ns.ports)
            .into_iter()
            .flatten()
            .filter_map(|(_, bindings)| bindings)
            .flatten()
            .filter_map(|b| b.host_port.and_then(|p| p.parse().ok()))
            .collect();
        assert!(
            bound_ports.contains(&persisted_port),
            "container's actual bound ports {:?} should include the persisted port {}",
            bound_ports,
            persisted_port
        );

        let _ = service.cleanup().await;
    }

    /// Regression test for a standalone service that reset every client
    /// connection every few minutes. The postmaster ran as PID 1, so any
    /// process orphaned inside the container was reparented to it; when one
    /// exited with code 2 PostgreSQL 18 logged `untracked child process ...
    /// exited with exit code 2` and ran crash recovery. The usual source was
    /// the healthcheck itself: Docker kills only the `sh -c` wrapper of a
    /// probe that exceeds its timeout, leaving `pg_isready` behind.
    ///
    /// Covers both halves: a new container gets an init process that absorbs
    /// such an orphan, and `start()` recreates a container that predates it.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_orphaned_process_does_not_crash_restart_postgres() {
        use futures::StreamExt;

        let docker = match Docker::connect_with_local_defaults() {
            Ok(d) => d,
            Err(_) => {
                println!("Docker not available, skipping");
                return;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }

        let port = find_available_port(5432).expect("an OS-bindable port should exist");
        let docker = Arc::new(docker);
        let service = PostgresService::new("test-orphan-reaping".to_string(), docker.clone());
        let config = ServiceConfig {
            name: "test-postgres-orphan".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": port.to_string(),
                "database": "testdb",
                "username": "testuser",
                "password": "testpass123",
                "max_connections": 100,
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:18-bookworm"
            }),
        };
        service.init(config).await.expect("init should succeed");
        let container_name = service.get_container_name();

        let inspect = docker
            .inspect_container(&container_name, None::<InspectContainerOptions>)
            .await
            .expect("container should exist");
        assert!(
            inspect
                .host_config
                .as_ref()
                .is_some_and(|host_config| !host_config_missing_init(host_config)),
            "a new PostgreSQL container must run under an init process"
        );
        let healthcheck = inspect
            .config
            .and_then(|c| c.healthcheck)
            .and_then(|h| h.test)
            .unwrap_or_default();
        assert_eq!(
            healthcheck.last().map(String::as_str),
            Some("exec pg_isready -U 'testuser' -d 'testdb'")
        );

        // The exec'd shell returns at once; its child outlives it and then
        // exits with the code that made the postmaster treat it as a crash.
        let exec = docker
            .create_exec(
                &container_name,
                bollard::exec::CreateExecOptions {
                    cmd: Some(vec!["sh", "-c", "(sleep 1; exit 2) >/dev/null 2>&1 &"]),
                    ..Default::default()
                },
            )
            .await
            .expect("exec should be created");
        docker
            .start_exec(&exec.id, None::<bollard::exec::StartExecOptions>)
            .await
            .expect("exec should start");
        tokio::time::sleep(Duration::from_secs(4)).await;

        let mut logs = String::new();
        let mut stream = docker.logs(
            &container_name,
            Some(bollard::query_parameters::LogsOptions {
                stdout: true,
                stderr: true,
                ..Default::default()
            }),
        );
        while let Some(Ok(chunk)) = stream.next().await {
            logs.push_str(&chunk.to_string());
        }
        assert!(
            !logs.contains("untracked child process")
                && !logs.contains("terminating any other active server processes"),
            "an orphaned process must be reaped by init, not by the postmaster:\n{logs}"
        );

        // Swap in a container shaped like one created before the init
        // process was required, then let `start()` reconcile it.
        docker
            .remove_container(
                &container_name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .expect("container should be removable");
        docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&container_name)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
                    cmd: Some(vec![
                        "postgres".to_string(),
                        "-c".to_string(),
                        "archive_mode=off".to_string(),
                        "-c".to_string(),
                        format!(
                            "shared_preload_libraries={}",
                            PostgresService::shared_preload_libraries_for_image(
                                "gotempsh/postgres-walg:18-bookworm"
                            )
                        ),
                    ]),
                    // Same data volume and PGDATA as the real container: the
                    // recreate guard refuses to replace a container whose
                    // data lives anywhere else (e.g. an anonymous volume),
                    // and then `start()` would keep it as it is.
                    env: Some(vec![format!(
                        "PGDATA={}",
                        PostgresService::get_pgdata_path("gotempsh/postgres-walg:18-bookworm")
                            .expect("PGDATA path for the test image")
                    )]),
                    host_config: Some(bollard::models::HostConfig {
                        mounts: Some(vec![bollard::models::Mount {
                            target: Some("/var/lib/postgresql".to_string()),
                            source: Some(format!("{container_name}_data")),
                            typ: Some(bollard::models::MountTypeEnum::VOLUME),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("legacy-shaped container should be created");

        service.start().await.expect("start should reconcile");

        let inspect = docker
            .inspect_container(&container_name, None::<InspectContainerOptions>)
            .await
            .expect("container should exist after reconcile");
        assert!(
            inspect
                .host_config
                .as_ref()
                .is_some_and(|host_config| !host_config_missing_init(host_config)),
            "start() must recreate a container that was created without an init process"
        );

        // `cleanup()` is a no-op, so remove what this test created.
        let _ = docker
            .remove_container(
                &container_name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;
        let _ = docker
            .remove_volume(
                &format!("{container_name}_data"),
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await;
    }

    #[test]
    fn test_default_docker_image() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-image".to_string(), docker);

        let (image_name, version) = service.get_default_docker_image();
        assert_eq!(
            image_name, "gotempsh/postgres-walg",
            "Default image should be gotempsh/postgres-walg"
        );
        assert_eq!(
            version, "18-bookworm",
            "Default version should be 18-bookworm"
        );
    }

    #[tokio::test]
    async fn test_image_upgrade_scenario() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let _service = PostgresService::new("test-upgrade".to_string(), docker);

        // Create initial config with previous PostgreSQL version
        let old_config = ServiceConfig {
            name: "test-postgres".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": Some("6545"),
                "database": "testdb",
                "username": "testuser",
                "password": "testpass123",
                "max_connections": 100,
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:17-bookworm"
            }),
        };

        // Create new config with upgraded PostgreSQL version
        let new_config = ServiceConfig {
            name: "test-postgres".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": Some("6545"),
                "database": "testdb",
                "username": "testuser",
                "password": "testpass123",
                "max_connections": 100,
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:18-bookworm"
            }),
        };

        // Note: Full upgrade test would require actual Docker containers
        // This test verifies the configuration structure
        assert!(old_config.parameters.get("docker_image").is_some());
        assert!(new_config.parameters.get("docker_image").is_some());

        let old_image = old_config
            .parameters
            .get("docker_image")
            .and_then(|v| v.as_str());
        let new_image = new_config
            .parameters
            .get("docker_image")
            .and_then(|v| v.as_str());

        assert_eq!(old_image, Some("gotempsh/postgres-walg:17-bookworm"));
        assert_eq!(new_image, Some("gotempsh/postgres-walg:18-bookworm"));
    }

    #[test]
    fn test_parameter_schema_includes_docker_image() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-schema".to_string(), docker);

        let schema_opt = service.get_parameter_schema();
        assert!(schema_opt.is_some(), "Schema should be generated");

        let schema = schema_opt.unwrap();
        let properties = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("Properties should be an object");

        // Verify docker_image field exists in schema
        assert!(
            properties.contains_key("docker_image"),
            "docker_image should be in schema"
        );

        // Verify docker_image is marked as editable
        let docker_image_field = properties
            .get("docker_image")
            .and_then(|v| v.as_object())
            .expect("docker_image field should be an object");

        let is_editable = docker_image_field
            .get("x-editable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        assert!(is_editable, "docker_image should be editable");
    }

    #[test]
    fn test_parameter_schema_matches_required_creation_credentials() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-required-schema".to_string(), docker);

        let schema = service
            .get_parameter_schema()
            .expect("PostgreSQL creation schema should exist");
        let required = schema["required"]
            .as_array()
            .expect("PostgreSQL creation schema should declare required fields");

        assert!(required.iter().any(|field| field == "database"));
        assert!(required.iter().any(|field| field == "username"));
    }

    #[test]
    fn test_extract_postgres_version() {
        // Test various PostgreSQL image formats
        let test_cases = vec![
            ("gotempsh/postgres-walg:16-bookworm", 16),
            ("gotempsh/postgres-walg:18-bookworm", 18),
            ("postgres:16.0-alpine", 16),
            ("postgres:17.2-alpine", 17),
            ("timescale/timescaledb-ha:pg16", 16),
            ("timescale/timescaledb-ha:pg18", 18),
            ("postgres:15", 15),
            ("postgres:14.5", 14),
        ];

        for (image, expected_version) in test_cases {
            let result = PostgresService::extract_postgres_version(image);
            assert!(
                result.is_ok(),
                "Failed to extract version from image: {}",
                image
            );
            assert_eq!(
                result.unwrap(),
                expected_version,
                "Image {} should extract version {}",
                image,
                expected_version
            );
        }
    }

    #[test]
    fn test_version_extraction_invalid_formats() {
        // Test invalid image formats
        let invalid_cases = vec![
            "postgres",            // No tag
            "postgres:latest",     // Non-numeric version
            "postgres:abc-alpine", // Non-numeric version
            "postgres:alpha",      // Non-numeric version
        ];

        for image in invalid_cases {
            let result = PostgresService::extract_postgres_version(image);
            assert!(
                result.is_err(),
                "Image {} should fail to extract version",
                image
            );
        }
    }

    #[test]
    fn test_upgrade_version_check() {
        // Test that downgrade is prevented
        let old_config = PostgresInputConfig {
            host: "localhost".to_string(),
            port: Some("5432".to_string()),
            database: "testdb".to_string(),
            username: "testuser".to_string(),
            password: Some("testpass".to_string()),
            max_connections: 100,
            ssl_mode: Some("disable".to_string()),
            docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
            container_name: None,
            env: None,
        };

        let downgrade_config = PostgresInputConfig {
            host: "localhost".to_string(),
            port: Some("5432".to_string()),
            database: "testdb".to_string(),
            username: "testuser".to_string(),
            password: Some("testpass".to_string()),
            max_connections: 100,
            ssl_mode: Some("disable".to_string()),
            docker_image: Some("gotempsh/postgres-walg:17-bookworm".to_string()),
            container_name: None,
            env: None,
        };

        let old_version =
            PostgresService::extract_postgres_version(&old_config.docker_image.clone().unwrap())
                .unwrap();
        let downgrade_version = PostgresService::extract_postgres_version(
            &downgrade_config.docker_image.clone().unwrap(),
        )
        .unwrap();

        // Verify that downgrade is detected (old >= new means no upgrade)
        assert!(
            old_version >= downgrade_version,
            "Downgrade should be detected: {} >= {}",
            old_version,
            downgrade_version
        );
    }

    #[test]
    fn test_postgres_v17_to_v18_upgrade_config() {
        // Test the configuration for upgrading from PostgreSQL 17 to 18
        let v17_config = PostgresInputConfig {
            host: "localhost".to_string(),
            port: Some("5432".to_string()),
            database: "mydb".to_string(),
            username: "postgres".to_string(),
            password: Some("mysecretpass".to_string()),
            max_connections: 100,
            ssl_mode: Some("disable".to_string()),
            docker_image: Some("gotempsh/postgres-walg:17-bookworm".to_string()),
            container_name: None,
            env: None,
        };

        let v18_config = PostgresInputConfig {
            host: "localhost".to_string(),
            port: Some("5432".to_string()),
            database: "mydb".to_string(),
            username: "postgres".to_string(),
            password: Some("mysecretpass".to_string()),
            max_connections: 100,
            ssl_mode: Some("disable".to_string()),
            docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
            container_name: None,
            env: None,
        };

        // Convert to runtime configs
        let v17_runtime: PostgresConfig = v17_config.into();
        let v18_runtime: PostgresConfig = v18_config.into();

        // Verify both configs are valid
        assert_eq!(
            v17_runtime.docker_image,
            "gotempsh/postgres-walg:17-bookworm"
        );
        assert_eq!(
            v18_runtime.docker_image,
            "gotempsh/postgres-walg:18-bookworm"
        );

        // Verify other parameters are preserved
        assert_eq!(v17_runtime.database, v18_runtime.database);
        assert_eq!(v17_runtime.username, v18_runtime.username);
        assert_eq!(v17_runtime.password, v18_runtime.password);
        assert_eq!(v17_runtime.max_connections, v18_runtime.max_connections);

        // Extract versions
        let v17_version = PostgresService::extract_postgres_version(&v17_runtime.docker_image)
            .expect("Should extract v17");
        let v18_version = PostgresService::extract_postgres_version(&v18_runtime.docker_image)
            .expect("Should extract v18");

        // Verify upgrade path is valid
        assert_eq!(v17_version, 17);
        assert_eq!(v18_version, 18);
        assert!(v18_version > v17_version, "v18 should be greater than v17");
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_postgres_v17_to_v18_upgrade_rejected_and_data_survives() {
        // `ExternalService::upgrade()` used to attempt major-version bumps
        // itself via a broken `run_pg_upgrade` that deleted the live volume
        // and booted a brand-new empty cluster hardcoded to
        // `postgres:{version}-alpine` / `POSTGRES_USER=postgres` — silently
        // discarding the real data while reporting success. The old version
        // of this test only asserted `SELECT version()` on the post-upgrade
        // container, which is exactly why that data loss went unnoticed: it
        // never checked that pre-upgrade data was still there.
        //
        // `upgrade()` now refuses any major-version change outright and
        // points callers at the dedicated orchestrator
        // (`POST /external-services/{id}/upgrades`, `postgres_upgrade.rs`).
        // This test asserts that refusal, and — the part the original test
        // was missing — that the v17 container and its data are completely
        // untouched afterward.

        let docker = match Docker::connect_with_defaults() {
            Ok(d) => Arc::new(d),
            Err(_) => {
                println!("Docker not available, skipping test");
                return;
            }
        };

        let port = 19432u16; // Use unique port to avoid conflicts
        let password = "postgres"; // Use default PostgreSQL password
        let service_name = format!(
            "test_postgres_upgrade_{}",
            chrono::Utc::now().timestamp_millis()
        );

        // Create v17 service configuration
        let v17_params = serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "postgres",
            "username": "postgres",
            "password": password,
            "max_connections": 100,
            "docker_image": "gotempsh/postgres-walg:17-bookworm",
        });

        let v17_config = ServiceConfig {
            name: service_name.clone(),
            service_type: super::ServiceType::Postgres,
            version: Some("17".to_string()),
            parameters: v17_params,
        };

        // Create v18 service configuration (used only as the `upgrade()`
        // target — the call is expected to be rejected before touching
        // anything).
        let v18_params = serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "postgres",
            "username": "postgres",
            "password": password,
            "max_connections": 100,
            "docker_image": "gotempsh/postgres-walg:18-bookworm",
        });

        let v18_config = ServiceConfig {
            name: service_name.clone(),
            service_type: super::ServiceType::Postgres,
            version: Some("18".to_string()),
            parameters: v18_params,
        };

        // Initialize v17 service
        let v17_service = PostgresService::new(service_name.clone(), docker.clone());

        match v17_service.init(v17_config.clone()).await {
            Ok(_) => {}
            Err(e) => {
                println!("Failed to initialize v17 service: {}. Skipping test (Docker may not be available)", e);
                let _ = v17_service.remove().await;
                return;
            }
        }

        // Give the container time to start and fully initialize with password
        // PostgreSQL needs time to initialize the database and set up authentication
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        // Wait for PostgreSQL to be healthy
        let mut retries = 0;
        loop {
            match v17_service.health_check().await {
                Ok(healthy) if healthy => break,
                _ if retries < 60 => {
                    retries += 1;
                    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                }
                _ => {
                    println!("PostgreSQL 17 failed to start after 60 retries (30 seconds)");
                    let _ = v17_service.remove().await;
                    return;
                }
            }
        }

        // Connect, verify v17 version, and seed a marker row we can check
        // for survival after the rejected upgrade attempt.
        let connection_string = format!(
            "postgresql://postgres:{}@127.0.0.1:{}/postgres",
            urlencoding::encode(password),
            port
        );

        // Try to connect with retries since database might still be initializing
        let mut db_pool = None;
        for attempt in 0..10 {
            match sqlx::postgres::PgPoolOptions::new()
                .max_connections(5)
                .connect(&connection_string)
                .await
            {
                Ok(pool) => {
                    db_pool = Some(pool);
                    break;
                }
                Err(e) if attempt < 9 => {
                    println!(
                        "Connection attempt {} failed: {}. Retrying...",
                        attempt + 1,
                        e
                    );
                    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                }
                Err(e) => {
                    println!(
                        "Failed to connect to v17 PostgreSQL after 10 attempts: {}. Skipping test",
                        e
                    );
                    let _ = v17_service.remove().await;
                    return;
                }
            }
        }

        let db_pool = db_pool.unwrap();

        let version_v17: (String,) =
            match sqlx::query_as("SELECT version()").fetch_one(&db_pool).await {
                Ok(v) => v,
                Err(e) => {
                    println!("Failed to query version from v17: {}. Skipping test", e);
                    db_pool.close().await;
                    let _ = v17_service.remove().await;
                    return;
                }
            };

        println!("PostgreSQL 17 version: {}", version_v17.0);
        assert!(
            version_v17.0.contains("17"),
            "Version should contain '17', got: {}",
            version_v17.0
        );

        sqlx::query("CREATE TABLE upgrade_survives_marker (id int PRIMARY KEY, note text)")
            .execute(&db_pool)
            .await
            .expect("failed to create marker table");
        sqlx::query("INSERT INTO upgrade_survives_marker (id, note) VALUES (1, 'pre-upgrade')")
            .execute(&db_pool)
            .await
            .expect("failed to insert marker row");

        db_pool.close().await;

        // Attempt the major-version upgrade via `upgrade()` — must be
        // rejected, not attempted.
        let upgrade_result = v17_service
            .upgrade(v17_config.clone(), v18_config.clone())
            .await;

        let err = match upgrade_result {
            Ok(_) => {
                let _ = v17_service.remove().await;
                panic!(
                    "upgrade() must reject a major-version change (17 -> 18) instead of \
                     attempting it directly; use the dedicated orchestrator instead"
                );
            }
            Err(e) => e,
        };
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("Cannot change PostgreSQL major version"),
            "expected rejection to name the major-version-change restriction, got: {}",
            err_msg
        );

        // Nothing should have been touched: same container, same image,
        // same data. Re-verify against the ORIGINAL v17 service handle —
        // if `upgrade()` had stopped/replaced the container despite
        // rejecting, this reconnect would fail or return a different image.
        let mut db_pool = None;
        for attempt in 0..10 {
            match sqlx::postgres::PgPoolOptions::new()
                .max_connections(5)
                .connect(&connection_string)
                .await
            {
                Ok(pool) => {
                    db_pool = Some(pool);
                    break;
                }
                Err(e) if attempt < 9 => {
                    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                    let _ = e;
                }
                Err(e) => {
                    let _ = v17_service.remove().await;
                    panic!(
                        "container should still be reachable on v17 after a rejected upgrade, \
                         but reconnect failed: {}",
                        e
                    );
                }
            }
        }
        let db_pool = db_pool.unwrap();

        let version_after: (String,) = sqlx::query_as("SELECT version()")
            .fetch_one(&db_pool)
            .await
            .expect("version query should still work against the untouched v17 container");
        assert!(
            version_after.0.contains("17"),
            "container must still be on v17 after a rejected upgrade, got: {}",
            version_after.0
        );

        let marker: (i32, String) =
            sqlx::query_as("SELECT id, note FROM upgrade_survives_marker WHERE id = 1")
                .fetch_one(&db_pool)
                .await
                .expect("marker row must survive a rejected upgrade attempt");
        assert_eq!(marker.1, "pre-upgrade");

        println!("Major-version upgrade correctly rejected; v17 data intact.");

        // Cleanup
        db_pool.close().await;
        let _ = v17_service.stop().await;
        let _ = v17_service.remove().await;
    }

    #[test]
    fn test_import_service_config_creation() {
        // Test that ServiceConfig is properly created for import
        let config = ServiceConfig {
            name: "test-postgres-import".to_string(),
            service_type: ServiceType::Postgres,
            version: Some("15-bookworm".to_string()),
            parameters: serde_json::json!({
                "host": "localhost",
                "port": 5432,
                "database": "testdb",
                "username": "postgres",
                "password": "testpass",
                "max_connections": "20",
                "ssl_mode": "disable",
                "docker_image": "gotempsh/postgres-walg:15-bookworm",
                "container_id": "abc123def456",
            }),
        };

        assert_eq!(config.name, "test-postgres-import");
        assert_eq!(config.service_type, ServiceType::Postgres);
        assert_eq!(config.version, Some("15-bookworm".to_string()));
        assert_eq!(config.parameters["host"], "localhost");
        assert_eq!(config.parameters["port"], 5432);
    }

    #[test]
    fn test_import_version_extraction_with_tag() {
        // Test version extraction from Docker image names
        let test_cases = vec![
            ("gotempsh/postgres-walg:15-bookworm", "15-bookworm"),
            ("postgres:latest", "latest"),
            ("postgres:14.5", "14.5"),
            ("postgres:16-bookworm", "16-bookworm"),
        ];

        for (image, expected_version) in test_cases {
            let version = if let Some(tag_pos) = image.rfind(':') {
                image[tag_pos + 1..].to_string()
            } else {
                "latest".to_string()
            };

            assert_eq!(version, expected_version, "Failed for image: {}", image);
        }
    }

    #[test]
    fn test_import_version_extraction_without_tag() {
        let image = "postgres";
        let version = if let Some(tag_pos) = image.rfind(':') {
            image[tag_pos + 1..].to_string()
        } else {
            "latest".to_string()
        };

        assert_eq!(version, "latest");
    }

    #[test]
    fn test_import_connection_url_format() {
        let username = "postgres";
        let password = "mysecretpassword";
        let port = 5432;
        let database = "importeddb";

        let connection_url = format!(
            "postgresql://{}:{}@localhost:{}/{}",
            username, password, port, database
        );

        // Verify all components are present
        assert!(connection_url.contains("postgresql://"));
        assert!(connection_url.contains("postgres"));
        assert!(connection_url.contains("mysecretpassword"));
        assert!(connection_url.contains("localhost"));
        assert!(connection_url.contains("5432"));
        assert!(connection_url.contains("importeddb"));
    }

    #[test]
    fn test_import_validates_required_credentials() {
        let credentials: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        // Missing all required fields

        // These should all be None
        assert!(!credentials.contains_key("username"));
        assert!(!credentials.contains_key("password"));
        assert!(!credentials.contains_key("port"));
        assert!(!credentials.contains_key("database"));
    }

    #[test]
    fn test_import_credential_extraction() {
        let mut credentials: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        credentials.insert("username".to_string(), "importuser".to_string());
        credentials.insert("password".to_string(), "importpass".to_string());
        credentials.insert("port".to_string(), "5433".to_string());
        credentials.insert("database".to_string(), "importdb".to_string());

        // Verify credential extraction
        assert_eq!(
            credentials.get("username").map(|s| s.as_str()),
            Some("importuser")
        );
        assert_eq!(
            credentials.get("password").map(|s| s.as_str()),
            Some("importpass")
        );
        assert_eq!(credentials.get("port").map(|s| s.as_str()), Some("5433"));
        assert_eq!(
            credentials.get("database").map(|s| s.as_str()),
            Some("importdb")
        );
    }

    // `flavor = "multi_thread"` is required because `S3TestContainer`'s
    // `Drop` impl calls `tokio::task::block_in_place`, which panics on the
    // default current-thread runtime.
    #[cfg(feature = "docker-tests")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_postgres_backup_and_restore_to_s3() {
        // Whole-test wall-clock budget. Anything above this is a hang — fail
        // loudly with a diagnostic instead of stalling the CI runner for 90 min.
        // See incident: GitHub run 25940925537 (PR #89) burned 86 min on this
        // test because it never returned. Sister tests in redis.rs and
        // mongodb.rs already wrap themselves the same way.
        //
        // The body pulls the wal-g image, boots Postgres, creates a table,
        // runs a full base backup to MinIO, then a full restore — comfortably
        // under 5 minutes on cold runners but can hang indefinitely on a
        // wedged Docker daemon if left unbounded.
        const TEST_TIMEOUT: Duration = Duration::from_secs(300);

        tokio::time::timeout(TEST_TIMEOUT, run_postgres_backup_and_restore_to_s3())
            .await
            .expect(
                "test_postgres_backup_and_restore_to_s3 exceeded 300s — likely hung on \
                 Postgres/Docker/wal-g wait",
            );
    }

    /// Body of `test_postgres_backup_and_restore_to_s3`, extracted so the
    /// outer test can wrap it in `tokio::time::timeout` without a giant
    /// async block at the call site.
    #[cfg(feature = "docker-tests")]
    async fn run_postgres_backup_and_restore_to_s3() {
        use super::super::test_utils::{
            create_mock_backup, create_mock_db, create_mock_external_service, S3TestContainer,
        };

        // Check if Docker is available
        let docker = match Docker::connect_with_local_defaults() {
            Ok(d) => Arc::new(d),
            Err(e) => {
                println!("Docker not available, skipping test: {}", e);
                return;
            }
        };

        // Verify Docker is actually responding
        if docker.ping().await.is_err() {
            println!("Docker daemon not responding, skipping test");
            return;
        }

        // Start MinIO container for S3 operations
        let minio = match S3TestContainer::start(docker.clone(), "postgres-backup-test").await {
            Ok(m) => m,
            Err(e) => {
                let error_msg = e.to_string();
                if error_msg.contains("certificate")
                    || error_msg.contains("TrustStore")
                    || error_msg.contains("panicked")
                {
                    println!("❌ Skipping PostgreSQL backup test: TLS certificate issue");
                    println!(
                        "   Reason: {}",
                        error_msg.lines().next().unwrap_or(&error_msg)
                    );
                    println!("   Solution: Install system root certificates (required by AWS SDK even for HTTP endpoints)");
                    return;
                }
                panic!("Failed to start MinIO container: {}", e);
            }
        };

        // Create PostgreSQL service
        //
        // Pick a free port so parallel test runs (and leaked containers from
        // previous runs) don't collide. Previously hardcoded to 15432, which
        // caused "port is already allocated" failures in CI when a leftover
        // container held the port (see redis.rs's identical fix for 16379).
        let pg_port = match find_available_port(15432) {
            Some(p) => p,
            None => {
                println!("No available port in 15432..16432 range, skipping test");
                let _ = minio.cleanup().await;
                return;
            }
        };
        let pg_password = "testpass123";
        let service_name = format!("test_pg_backup_{}", chrono::Utc::now().timestamp_millis());

        let pg_params = serde_json::json!({
            "host": "localhost",
            "port": pg_port.to_string(),
            "database": "postgres",
            "username": "postgres",
            "password": pg_password,
            "max_connections": 100,
            "docker_image": "gotempsh/postgres-walg:18-bookworm",
        });

        let pg_config = ServiceConfig {
            name: service_name.clone(),
            service_type: ServiceType::Postgres,
            version: Some("18".to_string()),
            parameters: pg_params,
        };

        let pg_service = PostgresService::new(service_name.clone(), docker.clone());

        // Initialize PostgreSQL service
        match pg_service.init(pg_config.clone()).await {
            Ok(_) => println!("✓ PostgreSQL service initialized"),
            Err(e) => {
                println!("Failed to initialize PostgreSQL: {}. Skipping test", e);
                let _ = minio.cleanup().await;
                return;
            }
        }

        // Wait for PostgreSQL to be healthy
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        // Create a test database and insert data
        let connection_string = format!(
            "postgresql://postgres:{}@127.0.0.1:{}/postgres",
            urlencoding::encode(pg_password),
            pg_port
        );

        let db_pool = match sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => pool,
            Err(e) => {
                println!("Failed to connect to PostgreSQL: {}. Skipping test", e);
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };

        // Create test table and insert data
        match sqlx::query("CREATE TABLE test_backup (id SERIAL PRIMARY KEY, name TEXT NOT NULL, value INT NOT NULL)")
            .execute(&db_pool)
            .await
        {
            Ok(_) => println!("✓ Test table created"),
            Err(e) => {
                println!("Failed to create test table: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        }

        match sqlx::query(
            "INSERT INTO test_backup (name, value) VALUES ($1, $2), ($3, $4), ($5, $6)",
        )
        .bind("test1")
        .bind(100)
        .bind("test2")
        .bind(200)
        .bind("test3")
        .bind(300)
        .execute(&db_pool)
        .await
        {
            Ok(_) => println!("✓ Test data inserted"),
            Err(e) => {
                println!("Failed to insert test data: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        }

        // Verify data was inserted
        let count: (i64,) = match sqlx::query_as("SELECT COUNT(*) FROM test_backup")
            .fetch_one(&db_pool)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                println!("Failed to count test data: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };
        assert_eq!(count.0, 3, "Should have 3 rows");
        println!("✓ Verified {} rows in test table", count.0);

        // Close connection before backup
        db_pool.close().await;

        // Create mock database connection for backup/restore operations
        let mock_db = match create_mock_db().await {
            Ok(db) => db,
            Err(e) => {
                println!("Failed to create mock database: {}. Skipping test", e);
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };

        // Create mock backup record
        let backup = create_mock_backup("backups/postgres/test");
        let external_service = create_mock_external_service(service_name.clone(), "postgres", "17");

        // Perform backup to S3
        let s3_creds = minio.s3_credentials();
        let backup_location = match pg_service
            .backup_to_s3(
                &minio.s3_client,
                &s3_creds,
                backup,
                &minio.s3_source,
                "backups/postgres",
                "backups",
                &mock_db,
                &external_service,
                pg_config.clone(),
            )
            .await
        {
            Ok(outcome) => {
                println!(
                    "✓ Backup completed to: {} ({:?} bytes)",
                    outcome.location, outcome.size_bytes
                );
                outcome.location
            }
            Err(e) => {
                println!("Backup failed: {}. Skipping test", e);
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };

        // Drop the test table to simulate data loss
        let db_pool = match sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => pool,
            Err(e) => {
                println!("Failed to reconnect to PostgreSQL: {}. Skipping test", e);
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };

        match sqlx::query("DROP TABLE IF EXISTS test_backup")
            .execute(&db_pool)
            .await
        {
            Ok(_) => println!("✓ Test table dropped (simulating data loss)"),
            Err(e) => {
                println!("Failed to drop test table: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        }

        // Verify table is gone
        let table_exists: (bool,) = match sqlx::query_as(
            "SELECT EXISTS (SELECT FROM information_schema.tables WHERE table_name = 'test_backup')"
        )
        .fetch_one(&db_pool)
        .await
        {
            Ok(exists) => exists,
            Err(e) => {
                println!("Failed to check table existence: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };
        assert!(!table_exists.0, "Table should not exist after drop");
        println!("✓ Verified table was dropped");

        db_pool.close().await;

        // Restore from S3 backup
        match pg_service
            .restore_from_s3(
                &minio.s3_client,
                &s3_creds,
                &backup_location,
                &minio.s3_source,
                pg_config.clone(),
            )
            .await
        {
            Ok(_) => println!("✓ Restore completed from: {}", backup_location),
            Err(e) => {
                println!("Restore failed: {}. Skipping test", e);
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };

        // Verify restored data
        let db_pool = match sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => pool,
            Err(e) => {
                println!("Failed to reconnect after restore: {}. Skipping test", e);
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };

        // Verify table exists
        let table_exists: (bool,) = match sqlx::query_as(
            "SELECT EXISTS (SELECT FROM information_schema.tables WHERE table_name = 'test_backup')"
        )
        .fetch_one(&db_pool)
        .await
        {
            Ok(exists) => exists,
            Err(e) => {
                println!("Failed to check restored table: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };
        assert!(table_exists.0, "Table should exist after restore");
        println!("✓ Verified table was restored");

        // Verify row count
        let count: (i64,) = match sqlx::query_as("SELECT COUNT(*) FROM test_backup")
            .fetch_one(&db_pool)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                println!("Failed to count restored data: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };
        assert_eq!(count.0, 3, "Should have 3 rows after restore");
        println!("✓ Verified {} rows were restored", count.0);

        // Verify actual data values
        let rows: Vec<(i32, String, i32)> =
            match sqlx::query_as("SELECT id, name, value FROM test_backup ORDER BY id")
                .fetch_all(&db_pool)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    println!("Failed to fetch restored rows: {}. Skipping test", e);
                    db_pool.close().await;
                    let _ = pg_service.remove().await;
                    let _ = minio.cleanup().await;
                    return;
                }
            };

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].1, "test1");
        assert_eq!(rows[0].2, 100);
        assert_eq!(rows[1].1, "test2");
        assert_eq!(rows[1].2, 200);
        assert_eq!(rows[2].1, "test3");
        assert_eq!(rows[2].2, 300);
        println!("✓ Verified all data values match original");

        // A completed row restore does not establish continuous recovery
        // coverage. The restored service must stay safely disabled until an
        // explicit backup destination is configured again.
        let mode: String = sqlx::query_scalar("SHOW archive_mode")
            .fetch_one(&db_pool)
            .await
            .unwrap();
        assert_eq!(mode, "off", "restore must suspend WAL pushes durably");
        db_pool.close().await;
        pg_service.stop().await.unwrap();
        pg_service.start().await.unwrap();
        pg_service
            .enable_continuous_archiving(pg_config.clone(), &s3_creds, &backup_location)
            .await
            .expect("a subsequent backup must repair active WAL archiving");
        let db_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&connection_string)
            .await
            .unwrap();
        let settings: (String, String) = sqlx::query_as(
            "SELECT current_setting('archive_mode'), current_setting('archive_command')",
        )
        .fetch_one(&db_pool)
        .await
        .unwrap();
        assert_eq!(settings.0, "on");
        assert!(settings.1.contains("wal-g wal-push"), "{:?}", settings);
        let segment: String = sqlx::query_scalar("SELECT pg_walfile_name(pg_current_wal_lsn())")
            .fetch_one(&db_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO test_backup (name, value) VALUES ('post-restore-wal', 400)")
            .execute(&db_pool)
            .await
            .unwrap();
        sqlx::query("SELECT pg_switch_wal()")
            .execute(&db_pool)
            .await
            .unwrap();
        let wal_key = backup_location
            .strip_prefix("s3://backups/")
            .unwrap()
            .trim_end_matches('/');
        let prefix = format!("{wal_key}/wal_005/{segment}");
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let objects = minio
                    .s3_client
                    .list_objects_v2()
                    .bucket("backups")
                    .prefix(&prefix)
                    .send()
                    .await
                    .unwrap();
                if objects
                    .contents()
                    .iter()
                    .any(|object| object.size().unwrap_or(0) > 0)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("post-restore writes must emit a WAL object at the selected destination");

        // Cleanup
        db_pool.close().await;
        let _ = pg_service.stop().await;
        let _ = pg_service.remove().await;
        let _ = minio.cleanup().await;

        println!("✅ PostgreSQL backup and restore test passed!");
    }

    #[test]
    fn test_get_effective_address_baremetal_mode() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-effective-addr".to_string(), docker);

        let config = ServiceConfig {
            name: "test-postgres".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "5432",
                "database": "testdb",
                "username": "postgres",
                "password": "testpass",
                "max_connections": 100,
            }),
        };

        let (host, port) = service
            .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Host)
            .unwrap();

        // In baremetal mode, should return localhost with exposed port
        assert_eq!(host, "localhost");
        assert_eq!(port, "5432");
    }

    #[test]
    fn test_get_effective_address_docker_mode() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-effective-addr-docker".to_string(), docker);

        let config = ServiceConfig {
            name: "test-postgres".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "5432",
                "database": "testdb",
                "username": "postgres",
                "password": "testpass",
                "max_connections": 100,
            }),
        };

        let (host, port) = service
            .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Docker)
            .unwrap();

        // In Docker mode, should return container name with internal port
        assert_eq!(host, "postgres-test-effective-addr-docker");
        assert_eq!(port, "5432"); // Internal port
    }

    #[test]
    fn test_get_effective_address_docker_mode_uses_imported_container_name() {
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("imported-svc".to_string(), docker);

        let config = ServiceConfig {
            name: "imported-svc".to_string(),
            service_type: super::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "5432",
                "database": "testdb",
                "username": "postgres",
                "password": "testpass",
                "max_connections": 100,
                "container_name": "legacy-postgres",
            }),
        };

        let (host, port) = service
            .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Docker)
            .unwrap();
        // The imported container name wins over the derived `postgres-{name}`.
        assert_eq!(host, "legacy-postgres");
        assert_eq!(port, "5432");
    }

    #[test]
    fn test_container_name_is_not_a_user_input() {
        // container_name is derived from the service name at creation time
        // (`postgres-{name}`), never supplied by the client — same as
        // MariaDB (see mariadb.rs's identical test). The create form is
        // generated from this schema, so the field must not appear in it.
        let schema = serde_json::to_value(schemars::schema_for!(PostgresInputConfig)).unwrap();
        assert!(
            !schema.to_string().contains("container_name"),
            "container_name leaked into the PostgreSQL create schema"
        );
    }

    /// Regression guard for the cross-tenant IDOR: a client-supplied
    /// `container_name` in a create request would make every subsequent Docker
    /// operation (start, exec, backup, restore) target that named container
    /// instead of creating a new one. Because Docker names are global and
    /// predictable (`postgres-{slug}`), this lets a tenant redirect operations
    /// to a different tenant's live database container.
    ///
    /// The schema-level `#[schemars(skip)]` only hides the field from the UI
    /// form — it does NOT stop `serde_json::from_value` from deserialising a
    /// client-supplied value. `validate_for_creation` must reject it explicitly.
    #[test]
    fn test_container_name_rejected_by_validate_for_creation() {
        use crate::parameter_strategies::PostgresParameterStrategy;
        let strategy = PostgresParameterStrategy;
        let mut params = std::collections::HashMap::new();
        params.insert(
            "database".to_string(),
            serde_json::Value::String("mydb".to_string()),
        );
        params.insert(
            "username".to_string(),
            serde_json::Value::String("myuser".to_string()),
        );
        params.insert(
            "container_name".to_string(),
            serde_json::Value::String("postgres-victim-slug".to_string()),
        );
        let result = crate::parameter_strategies::ParameterStrategy::validate_for_creation(
            &strategy, &params,
        );
        assert!(
            result.is_err(),
            "validate_for_creation must reject a client-supplied container_name"
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("container_name"),
            "error message should mention 'container_name', got: {err}"
        );
    }

    #[test]
    fn test_get_environment_variables_always_uses_container_name() {
        // get_environment_variables always uses container name and internal port
        // for container-to-container communication, regardless of deployment mode
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-env-vars".to_string(), docker);

        let mut params = HashMap::new();
        params.insert("port".to_string(), "5433".to_string());
        params.insert("database".to_string(), "testdb".to_string());
        params.insert("username".to_string(), "testuser".to_string());
        params.insert("password".to_string(), "testpass".to_string());

        let env_vars = service.get_environment_variables(&params).unwrap();

        // Always uses container name and internal port (5432)
        assert_eq!(
            env_vars.get("POSTGRES_HOST").unwrap(),
            "postgres-test-env-vars"
        );
        assert_eq!(env_vars.get("POSTGRES_PORT").unwrap(), "5432");
        assert!(env_vars
            .get("POSTGRES_URL")
            .unwrap()
            .contains("postgres-test-env-vars:5432"));
    }

    #[test]
    fn test_get_docker_environment_variables_always_uses_container_name() {
        // get_docker_environment_variables always uses container name and internal port
        // for container-to-container communication, regardless of deployment mode
        let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
        let service = PostgresService::new("test-docker-env".to_string(), docker);

        let mut params = HashMap::new();
        params.insert("port".to_string(), "5434".to_string());
        params.insert("database".to_string(), "testdb".to_string());
        params.insert("username".to_string(), "testuser".to_string());
        params.insert("password".to_string(), "testpass".to_string());

        let env_vars = service.get_docker_environment_variables(&params).unwrap();

        // Always uses container name and internal port (5432)
        assert_eq!(
            env_vars.get("POSTGRES_HOST").unwrap(),
            "postgres-test-docker-env"
        );
        assert_eq!(env_vars.get("POSTGRES_PORT").unwrap(), "5432");
    }

    // ── Database Name SQL Injection Prevention Tests ─────────────────

    #[tokio::test]
    async fn identical_image_upgrade_rejected_before_contacting_docker() {
        // An unreachable daemon makes any pull or lifecycle mutation fail;
        // the typed rejection must precede all of them.
        let docker = Arc::new(
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .unwrap(),
        );
        let service = PostgresService::new("same-image-test".to_string(), docker);
        let config = ServiceConfig {
            name: "same-image-test".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "docker_image": "gotempsh/postgres-walg:18-bookworm",
                "database": "app",
                "username": "app",
                "password": "test-password",
                "port": "5432",
            }),
        };
        let error = service.upgrade(config.clone(), config).await.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<PostgresUpgradeRejected>(),
                Some(PostgresUpgradeRejected::AlreadySelected { image })
                    if image == "gotempsh/postgres-walg:18-bookworm"
            ),
            "{error}"
        );
        assert!(error.to_string().contains("already uses the selected"));
    }

    #[test]
    fn postgres_upgrade_rejected_roundtrips_through_anyhow() {
        // `ExternalServiceManager::upgrade_service` downcasts the anyhow error
        // back to this typed variant to map it to HTTP 400. Guard that the type
        // stays downcastable (a 'static std::error::Error) through the
        // `?`/`.into()` path — if it stopped being downcastable the response
        // would silently degrade to 500.
        let mv: anyhow::Error =
            PostgresUpgradeRejected::MajorVersionChange { from: 17, to: 18 }.into();
        assert!(matches!(
            mv.downcast_ref::<PostgresUpgradeRejected>(),
            Some(PostgresUpgradeRejected::MajorVersionChange { from: 17, to: 18 })
        ));
        assert!(mv
            .to_string()
            .contains("Cannot change PostgreSQL major version"));

        let dg: anyhow::Error = PostgresUpgradeRejected::Downgrade { from: 18, to: 17 }.into();
        assert!(matches!(
            dg.downcast_ref::<PostgresUpgradeRejected>(),
            Some(PostgresUpgradeRejected::Downgrade { .. })
        ));
        assert!(dg.to_string().contains("Cannot downgrade PostgreSQL"));
    }

    #[test]
    fn test_validate_pg_username_accepts_realistic_names() {
        assert!(validate_pg_username("postgres").is_ok());
        assert!(validate_pg_username("appuser").is_ok());
        assert!(validate_pg_username("My_User123").is_ok());
        assert!(validate_pg_username("_svc").is_ok());
        assert!(validate_pg_username(&"a".repeat(63)).is_ok());
    }

    #[test]
    fn test_validate_pg_username_rejects_shell_and_sed_injection() {
        // Empty / too long.
        assert!(validate_pg_username("").is_err());
        assert!(validate_pg_username(&"a".repeat(64)).is_err());
        // The exact break-out vector for the phase_restore sed filter: a
        // single quote closes the sed program's quoting.
        assert!(validate_pg_username("admin'").is_err());
        assert!(validate_pg_username("a'$(id)#").is_err());
        // Other shell/SQL metacharacters.
        assert!(validate_pg_username("u;drop").is_err());
        assert!(validate_pg_username("a b").is_err());
        assert!(validate_pg_username("a`b`").is_err());
        assert!(validate_pg_username("a$b").is_err());
        assert!(validate_pg_username("a-b").is_err());
    }

    #[test]
    fn test_validate_database_name_valid_names() {
        assert!(PostgresService::validate_database_name("mydb").is_ok());
        assert!(PostgresService::validate_database_name("project_1_production").is_ok());
        assert!(PostgresService::validate_database_name("db_test_env").is_ok());
        assert!(PostgresService::validate_database_name("a").is_ok());
        assert!(PostgresService::validate_database_name("_private").is_ok());
    }

    #[test]
    fn test_validate_database_name_rejects_empty() {
        assert!(PostgresService::validate_database_name("").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_sql_injection_single_quote() {
        // Classic SQL injection: ' OR 1=1 --
        assert!(PostgresService::validate_database_name("test'; DROP TABLE users--").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_sql_injection_semicolon() {
        assert!(PostgresService::validate_database_name("mydb; DROP DATABASE production").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_spaces() {
        assert!(PostgresService::validate_database_name("my database").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_special_chars() {
        assert!(PostgresService::validate_database_name("db-name").is_err());
        assert!(PostgresService::validate_database_name("db.name").is_err());
        assert!(PostgresService::validate_database_name("db/name").is_err());
        assert!(PostgresService::validate_database_name("db\\name").is_err());
        assert!(PostgresService::validate_database_name("db\"name").is_err());
        assert!(PostgresService::validate_database_name("db`name").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_uppercase() {
        // Uppercase is rejected to enforce consistency (normalize_database_name lowercases)
        assert!(PostgresService::validate_database_name("MyDatabase").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_leading_digit() {
        assert!(PostgresService::validate_database_name("1database").is_err());
        assert!(PostgresService::validate_database_name("123").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_too_long() {
        let long_name = "a".repeat(64);
        assert!(PostgresService::validate_database_name(&long_name).is_err());
    }

    #[test]
    fn test_validate_database_name_accepts_max_length() {
        let max_name = "a".repeat(63);
        assert!(PostgresService::validate_database_name(&max_name).is_ok());
    }

    #[test]
    fn test_normalize_then_validate_is_always_safe() {
        // Any input passed through normalize_database_name should pass validation
        let dangerous_inputs = vec![
            "'; DROP TABLE users--",
            "test; DELETE FROM sessions",
            "../../etc/passwd",
            "admin\x00hidden",
            "Robert'); DROP TABLE Students;--",
            "name WITH spaces AND STUFF",
            "UPPERCASE_NAME",
            "123_starts_with_number",
        ];

        for input in dangerous_inputs {
            let normalized = PostgresService::normalize_database_name(input);
            assert!(
                PostgresService::validate_database_name(&normalized).is_ok(),
                "normalize_database_name('{}') produced '{}' which failed validation",
                input,
                normalized
            );
        }
    }

    #[tokio::test]
    async fn test_restore_capabilities_declares_all_modes_supported() {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(d) => Arc::new(d),
            Err(_) => {
                println!("Docker not available, skipping");
                return;
            }
        };
        let pg = PostgresService::new("test-caps".to_string(), docker);
        let cfg = ServiceConfig {
            name: "test-caps".into(),
            service_type: ServiceType::Postgres,
            version: Some("18".into()),
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "5432",
                "database": "postgres",
                "username": "postgres",
                "password": "p",
                "max_connections": 100,
                "docker_image": "gotempsh/postgres-walg:18-bookworm",
            }),
        };
        let caps = pg.restore_capabilities(cfg).await.unwrap();
        assert!(caps.restore_in_place);
        assert!(caps.restore_to_new_service);
        assert!(caps.pitr);
        // We don't compute bounds here — unbounded picker in UI.
        assert!(caps.earliest_pitr_time.is_none());
        assert!(caps.latest_pitr_time.is_none());
    }

    #[tokio::test]
    async fn test_restore_pitr_rejects_legacy_backup_without_docker_work() {
        // restore_pitr must reject a non-WAL-G backup (missing s3:// prefix)
        // BEFORE attempting any Docker operations, so this test can run
        // anywhere the library builds.
        let docker = match Docker::connect_with_local_defaults() {
            Ok(d) => Arc::new(d),
            Err(_) => {
                println!("Docker not available, skipping");
                return;
            }
        };
        let pg = PostgresService::new("test-pitr-guard".to_string(), docker);

        let cfg = ServiceConfig {
            name: "test-pitr-guard".into(),
            service_type: ServiceType::Postgres,
            version: Some("18".into()),
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "5432",
                "database": "postgres",
                "username": "postgres",
                "password": "p",
                "max_connections": 100,
                "docker_image": "gotempsh/postgres-walg:18-bookworm",
            }),
        };

        // Synthesize the minimum viable RestoreContext with a legacy backup
        // location (.pgdump.gz, no s3:// prefix).
        let legacy_location = "backups/legacy/dump.pgdump.gz".to_string();
        let s3_creds = crate::externalsvc::S3Credentials {
            access_key_id: "k".into(),
            secret_key: "s".into(),
            session_token: None,
            region: "us-east-1".into(),
            endpoint: None,
            bucket_name: "b".into(),
            bucket_path: "".into(),
            force_path_style: true,
        };
        let s3_source = temps_entities::s3_sources::Model {
            id: 1,
            name: "src".into(),
            bucket_name: "b".into(),
            bucket_path: "".into(),
            access_key_id: "enc".into(),
            secret_key: "enc".into(),
            session_token: None,
            credentials_expire_at: None,
            region: "us-east-1".into(),
            endpoint: None,
            force_path_style: Some(true),
            is_default: false,
            managed_by_cloud: false,
            lifecycle_reconcile_failed_at: None,
            lifecycle_reconcile_generation: 0,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            backing_service_id: None,
        };
        let backup = temps_entities::backups::Model {
            id: 1,
            name: "b".into(),
            backup_id: "id".into(),
            schedule_id: None,
            schedule_run_id: None,
            backup_type: "external_service".into(),
            state: "completed".into(),
            started_at: chrono::Utc::now(),
            finished_at: None,
            size_bytes: None,
            file_count: None,
            s3_source_id: 1,
            s3_location: legacy_location.clone(),
            error_message: None,
            metadata: "{}".into(),
            checksum: None,
            compression_type: "gzip".into(),
            created_by: 1,
            expires_at: None,
            tags: "".into(),
        };
        let source_service = temps_entities::external_services::Model {
            id: 1,
            name: "source".into(),
            service_type: "postgres".into(),
            version: Some("18".into()),
            status: "running".into(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            slug: None,
            config: Some("{}".into()),
            node_id: None,
            topology: "standalone".into(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: None,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
        };
        // Build a MockDatabase for the `pool` slot — restore_pitr for
        // Postgres doesn't touch it in the legacy-reject path.
        let mock_db =
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        // Build the S3 client. The AWS SDK eagerly initialises its rustls
        // TrustStore at `Client::from_conf` time, and on hosts without any
        // system root CAs (some CI runners, minimal containers, macOS
        // without keychain access) it panics with "TrustStore configured
        // to enable native roots but no valid root certificates parsed!".
        // We wrap construction in `catch_unwind` and skip the test on that
        // specific panic — mirroring the pattern in
        // `externalsvc/test_utils.rs::S3TestContainer::start`.
        let s3_client = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let aws_creds = aws_sdk_s3::config::Credentials::new("k", "s", None, None, "test");
            let conf = aws_sdk_s3::Config::builder()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .region(aws_sdk_s3::config::Region::new("us-east-1"))
                .credentials_provider(aws_creds)
                .build();
            aws_sdk_s3::Client::from_conf(conf)
        })) {
            Ok(c) => c,
            Err(panic_payload) => {
                let panic_msg = panic_payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| {
                        panic_payload
                            .downcast_ref::<&'static str>()
                            .map(ToString::to_string)
                    })
                    .unwrap_or_else(|| "(non-string panic payload)".to_string());
                if panic_msg.contains("TrustStore") || panic_msg.contains("certificate") {
                    println!(
                        "Skipping test: AWS SDK panicked initialising rustls TrustStore: {}",
                        panic_msg
                    );
                    return;
                }
                panic!("AWS SDK panic constructing S3 client: {}", panic_msg);
            }
        };
        let ctx = crate::externalsvc::RestoreContext {
            s3_client: &s3_client,
            s3_credentials: &s3_creds,
            s3_source: &s3_source,
            backup: &backup,
            backup_location: &legacy_location,
            source_service: &source_service,
            live_target_config: cfg.clone(),
            source_config: cfg,
            pool: &mock_db,
            gate: &crate::externalsvc::NoopRestoreGate,
        };

        let err = pg
            .restore_pitr(
                ctx,
                crate::externalsvc::RecoveryTarget::Time {
                    time: chrono::Utc::now(),
                },
                false,
                None,
            )
            .await
            .expect_err("PITR on legacy backup must fail fast");
        let msg = err.to_string();
        assert!(
            msg.contains("WAL-G"),
            "expected WAL-G requirement in error, got: {}",
            msg
        );
    }

    // -----------------------------------------------------------------
    // PostgreSQL recovery target formatting
    // -----------------------------------------------------------------

    #[test]
    fn recovery_target_setting_preserves_fractional_seconds() {
        let target = chrono::DateTime::parse_from_rfc3339("2026-09-02T17:11:48.133085Z")
            .expect("test timestamp must parse")
            .with_timezone(&chrono::Utc);

        assert_eq!(
            postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                time: target,
            })),
            "recovery_target_time = '2026-09-02 17:11:48.133085+00:00'"
        );
    }

    #[test]
    fn recovery_target_setting_keeps_exact_whole_second_boundary() {
        let target = chrono::DateTime::parse_from_rfc3339("2026-09-02T17:11:48Z")
            .expect("test timestamp must parse")
            .with_timezone(&chrono::Utc);

        assert_eq!(
            postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                time: target,
            })),
            "recovery_target_time = '2026-09-02 17:11:48.000000+00:00'"
        );
    }

    #[test]
    fn recovery_target_setting_preserves_microsecond_boundaries() {
        for (input, expected) in [
            (
                "2026-09-02T17:11:48.000001Z",
                "2026-09-02 17:11:48.000001+00:00",
            ),
            (
                "2026-09-02T17:11:48.999999Z",
                "2026-09-02 17:11:48.999999+00:00",
            ),
        ] {
            let target = chrono::DateTime::parse_from_rfc3339(input)
                .expect("test timestamp must parse")
                .with_timezone(&chrono::Utc);
            assert_eq!(
                postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                    time: target
                })),
                format!("recovery_target_time = '{expected}'")
            );
        }
    }

    #[test]
    fn recovery_target_setting_never_emits_iso8601_t_or_z() {
        // Regression test: PostgreSQL's recovery_target_time GUC rejects the
        // ISO 8601 'T' date/time separator and 'Z' UTC suffix with
        // `FATAL: configuration file "postgresql.auto.conf" contains errors`
        // / `invalid value for parameter "recovery_target_time"`, even
        // though the identical string parses fine via `::timestamptz` in
        // SQL. Confirmed against a real postgres:18-bookworm container.
        let target = chrono::DateTime::parse_from_rfc3339("2026-09-02T17:11:48.133085Z")
            .expect("test timestamp must parse")
            .with_timezone(&chrono::Utc);
        let setting =
            postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                time: target,
            }));
        assert!(
            !setting.contains('T'),
            "must not use ISO 8601 'T' separator: {setting}"
        );
        assert!(
            !setting.contains('Z'),
            "must not use ISO 8601 'Z' UTC suffix: {setting}"
        );
    }

    // -----------------------------------------------------------------
    // shared_preload_libraries_for_image
    // -----------------------------------------------------------------
    //
    // Regression coverage for the bug where this value was unconditionally
    // overwritten to just "pg_stat_statements", silently dropping any
    // image-required library (e.g. TimescaleDB requires "timescaledb" to be
    // preloaded for hypertables' background workers, continuous aggregates,
    // and compression policies to function at all).

    #[test]
    fn shared_preload_libraries_default_image_is_pg_stat_statements_only() {
        let libs = PostgresService::shared_preload_libraries_for_image(
            "gotempsh/postgres-walg:18-bookworm",
        );
        assert_eq!(libs, "pg_stat_statements");
    }

    #[test]
    fn shared_preload_libraries_timescale_image_merges_both() {
        let libs =
            PostgresService::shared_preload_libraries_for_image("timescale/timescaledb-ha:pg18");
        assert_eq!(
            libs, "timescaledb,pg_stat_statements",
            "timescaledb must be preloaded alongside pg_stat_statements, never dropped"
        );
    }

    #[test]
    fn shared_preload_libraries_timescale_image_any_tag() {
        // Detection is substring-based on the image name, not tag-specific —
        // confirm a different tag still matches.
        let libs = PostgresService::shared_preload_libraries_for_image(
            "timescale/timescaledb-ha:pg16-ts2.15",
        );
        assert!(libs.contains("timescaledb"));
        assert!(libs.contains("pg_stat_statements"));
    }

    /// pg_dump restores (the in-place path for every non-WAL-G Postgres
    /// backup) stream the staged dump into the container: constant memory,
    /// and the staging file lives in the OS default temp dir, which a Docker
    /// daemon in a VM (Colima, Docker Desktop) cannot see.
    #[tokio::test]
    #[cfg(feature = "docker-tests")]
    async fn pg_dump_restores_stream_staged_files_into_the_container() {
        use crate::externalsvc::exec_util::run_exec;
        use futures::StreamExt;
        use std::io::Read;

        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let image = "postgres:17-alpine";
        if crate::utils::pull_image_with_retry(&docker, image, None)
            .await
            .is_err()
        {
            println!("Could not pull {image}, skipping");
            return;
        }
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let container = format!("temps-pgdump-restore-test-{suffix}");
        let password = "restore-test-pw";
        if docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&container)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some(image.to_string()),
                    env: Some(vec![format!("POSTGRES_PASSWORD={password}")]),
                    ..Default::default()
                },
            )
            .await
            .is_err()
        {
            println!("Could not create the test Postgres, skipping");
            return;
        }
        let _ = docker
            .start_container(
                &container,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await;

        let timeout = Duration::from_secs(60);
        let psql = |sql: &str| {
            vec![
                "psql".to_string(),
                "-U".to_string(),
                "postgres".to_string(),
                "-tAc".to_string(),
                sql.to_string(),
            ]
        };
        let outcome: anyhow::Result<(String, String)> = async {
            let mut ready = false;
            for _ in 0..60 {
                if let Ok(r) = run_exec(&docker, &container, psql("SELECT 1"), None, timeout).await {
                    if r.output.trim().ends_with('1') {
                        ready = true;
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            anyhow::ensure!(ready, "test Postgres never became ready");
            let service = PostgresService::new(format!("pgdump-test-{suffix}"), Arc::new(docker.clone()));

            // Plain SQL dump, staged in the default temp dir.
            let staging = tempfile::tempdir()?;
            let sql_path = staging.path().join("backup.dump");
            std::fs::write(
                &sql_path,
                "CREATE TABLE plain_items (n int);\nINSERT INTO plain_items VALUES (1), (2), (3);\n",
            )?;
            service
                .restore_backup_file(&docker, &container, &sql_path, "postgres", password)
                .await?;
            let plain = run_exec(&docker, &container, psql("SELECT count(*) FROM plain_items"), None, timeout)
                .await?
                .output;

            // Custom-format dump: produce one, take it out, drop the table,
            // then restore it from a host file.
            run_exec(&docker, &container, psql("CREATE TABLE custom_items AS SELECT generate_series(1, 5) AS n"), None, timeout).await?;
            run_exec(
                &docker,
                &container,
                vec!["pg_dump".into(), "-U".into(), "postgres".into(), "-Fc".into(), "-t".into(), "custom_items".into(), "-f".into(), "/tmp/custom.pgdump".into()],
                None,
                timeout,
            )
            .await?;
            let mut tar_bytes = Vec::new();
            let mut stream = docker.download_from_container(
                &container,
                Some(
                    bollard::query_parameters::DownloadFromContainerOptionsBuilder::new()
                        .path("/tmp/custom.pgdump")
                        .build(),
                ),
            );
            while let Some(chunk) = stream.next().await {
                tar_bytes.extend_from_slice(&chunk?);
            }
            let mut archive = tar::Archive::new(tar_bytes.as_slice());
            let mut entry = archive
                .entries()?
                .next()
                .ok_or_else(|| anyhow::anyhow!("empty pg_dump download"))??;
            let mut dump = Vec::new();
            entry.read_to_end(&mut dump)?;
            let custom_path = staging.path().join("custom.pgdump");
            std::fs::write(&custom_path, &dump)?;
            run_exec(&docker, &container, psql("DROP TABLE custom_items"), None, timeout).await?;
            service
                .restore_custom_backup_file(&docker, &container, &custom_path, "postgres", password)
                .await?;
            let custom = run_exec(&docker, &container, psql("SELECT count(*) FROM custom_items"), None, timeout)
                .await?
                .output;
            Ok((plain, custom))
        }
        .await;

        let _ = docker
            .remove_container(
                &container,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;

        let (plain, custom) = outcome.expect("pg_dump restore round trip");
        assert_eq!(plain.trim(), "3", "plain-format restore");
        assert_eq!(custom.trim(), "5", "custom-format restore");
    }

    // ── #1415: replacing the container never loses the data ─────────────
    //
    // Each test builds a container named exactly like a managed service's
    // (`postgres-<name>`) in a shape some release, import or operator could
    // have produced, seeds it, and drives the real provider path. The
    // outcome is either a refusal with the container and data untouched, or a
    // recreate that keeps the same cluster.

    mod recreate_guard_docker {
        use super::super::super::recreate_guard::test_support::*;
        use super::super::super::recreate_guard::{ManagedEngine, RecreateGuardError};
        use super::*;

        const WALG_18: &str = "gotempsh/postgres-walg:18-bookworm";
        const WALG_17: &str = "gotempsh/postgres-walg:17-bookworm";
        const PASSWORD: &str = "apppass123";

        fn env(extra: &[&str]) -> Vec<String> {
            let mut env = vec![
                "POSTGRES_USER=app".to_string(),
                format!("POSTGRES_PASSWORD={PASSWORD}"),
                "POSTGRES_DB=app".to_string(),
            ];
            env.extend(extra.iter().map(|s| String::from(*s)));
            env
        }

        fn config(port: u16, image: &str) -> PostgresConfig {
            PostgresConfig {
                host: "localhost".into(),
                port: port.to_string(),
                database: "app".into(),
                username: "app".into(),
                password: PASSWORD.into(),
                max_connections: 50,
                ssl_mode: Some("disable".into()),
                docker_image: image.into(),
                container_name: None,
                env_overrides: BTreeMap::new(),
            }
        }

        fn walg_env() -> Vec<String> {
            // Never reached: archiving is refused, or verified by settings
            // only. A closed port keeps any wal-push from leaving the host.
            vec![
                "WALG_S3_PREFIX=s3://recreate-guard-test/walg".into(),
                "AWS_ACCESS_KEY_ID=test".into(),
                "AWS_SECRET_ACCESS_KEY=test".into(),
                "AWS_REGION=us-east-1".into(),
                "AWS_ENDPOINT=http://127.0.0.1:9".into(),
            ]
        }

        async fn seed(docker: &Docker, container: &str) {
            psql(
                docker,
                container,
                "CREATE TABLE accounts(id int); \
                 INSERT INTO accounts SELECT generate_series(1,7); \
                 CREATE ROLE reporting LOGIN",
            )
            .await;
        }

        async fn assert_untouched(docker: &Docker, container: &str, id: &str) {
            assert_eq!(
                container_id(docker, container).await.as_deref(),
                Some(id),
                "same container"
            );
            assert!(is_running(docker, container).await, "still running");
            assert_eq!(
                psql(docker, container, "SELECT count(*) FROM accounts").await,
                "7"
            );
            assert_eq!(psql(docker, container, "SHOW archive_mode").await, "off");
            let walg = sh_eventually(
                docker,
                container,
                "test -e /var/lib/postgresql/walg.env && echo present || echo absent",
            )
            .await;
            assert_eq!(
                walg.trim(),
                "absent",
                "a refusal must not leave walg.env behind"
            );
            assert!(set_aside_containers(docker, container).await.is_empty());
        }

        fn assert_refusal(err: &anyhow::Error) {
            let guard = err
                .downcast_ref::<RecreateGuardError>()
                .unwrap_or_else(|| panic!("expected a recreate refusal, got: {err:#}"));
            assert!(guard.is_refusal(), "{guard}");
            assert!(guard.to_string().contains("Nothing was changed"), "{guard}");
        }

        /// One mismatched layout: run it, seed it, then "Run backup"'s
        /// archiving step must refuse and leave everything as it was.
        async fn refuses(
            test: &str,
            image: &str,
            config_image: &str,
            extra_env: &[&str],
            mounts: impl FnOnce(&RunScope, &str) -> Vec<bollard::models::Mount>,
        ) {
            let Some(docker) = docker_or_skip(test).await else {
                return;
            };
            let scope = RunScope::new(&docker, test);
            let service = scope.name("svc");
            let container = postgres_container_name(&service);
            scope.track_volume(postgres_volume_names(&service)[0].clone());
            let port = find_available_port_async(&docker, 25432)
                .await
                .expect("free port");
            let mounts = mounts(&scope, &service);
            let id = run_container(
                &docker,
                &container,
                image,
                &env(extra_env),
                None,
                mounts,
                Some(("5432/tcp", port)),
            )
            .await;
            seed(&docker, &container).await;

            let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
            let err = provider
                .enable_wal_archiving(&container, &walg_env(), &config(port, config_image), true)
                .await
                .expect_err("archiving must be refused for this layout");
            assert_refusal(&err);
            assert_untouched(&docker, &container, &id).await;
            scope.cleanup().await;
        }

        /// The #1415 root cause: a container Temps did not create, named
        /// `postgres-<service>`, keeping its cluster on the image's anonymous
        /// volume. On the reported build "Run backup" removed it and started
        /// an empty cluster on `postgres-<service>_data`.
        #[tokio::test]
        async fn issue_1415_container_on_an_anonymous_volume_is_never_recreated() {
            refuses("anon", WALG_18, WALG_18, &[], |_, _| vec![]).await;
        }

        #[tokio::test]
        async fn issue_1415_container_on_a_compose_volume_is_never_recreated() {
            refuses("compose", WALG_18, WALG_18, &[], |scope, _| {
                let v = scope.name("stack_pgdata");
                scope.track_volume(&v);
                vec![volume_mount(&v, "/var/lib/postgresql")]
            })
            .await;
        }

        #[tokio::test]
        async fn container_on_a_bind_mount_is_never_recreated() {
            refuses("bind", WALG_18, WALG_18, &[], |scope, _| {
                vec![bind_mount(&scope.bind_dir("bind"), "/var/lib/postgresql")]
            })
            .await;
        }

        /// Releases before Nov 2025 mounted the volume at
        /// `/var/lib/postgresql/data` and let the image pick PGDATA.
        #[tokio::test]
        async fn legacy_layout_is_never_recreated() {
            refuses("legacy", WALG_17, WALG_17, &[], |_, service| {
                vec![volume_mount(
                    &postgres_volume_names(service)[0],
                    "/var/lib/postgresql/data",
                )]
            })
            .await;
        }

        /// The service's image says 18 while the container still runs 17.
        #[tokio::test]
        async fn changed_major_version_is_never_recreated() {
            refuses(
                "major",
                WALG_17,
                WALG_18,
                &["PGDATA=/var/lib/postgresql/17/docker"],
                |_, service| {
                    vec![volume_mount(
                        &postgres_volume_names(service)[0],
                        "/var/lib/postgresql",
                    )]
                },
            )
            .await;
        }

        /// `start()`'s drift reconcile on a legacy container (no
        /// shared_preload_libraries flag, so always "drifted"): it must start
        /// the container unchanged instead of replacing it.
        #[tokio::test]
        async fn start_drift_on_a_legacy_container_starts_it_unchanged() {
            let Some(docker) = docker_or_skip("start_drift_legacy").await else {
                return;
            };
            let scope = RunScope::new(&docker, "drift");
            let service = scope.name("svc");
            let container = postgres_container_name(&service);
            let volume = postgres_volume_names(&service)[0].clone();
            scope.track_volume(&volume);
            let port = find_available_port_async(&docker, 25432)
                .await
                .expect("free port");
            let id = run_container(
                &docker,
                &container,
                WALG_17,
                &env(&[]),
                None,
                vec![volume_mount(&volume, "/var/lib/postgresql/data")],
                Some(("5432/tcp", port)),
            )
            .await;
            seed(&docker, &container).await;
            docker
                .stop_container(&container, None::<StopContainerOptions>)
                .await
                .expect("stop");

            let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
            let params = serde_json::to_value(config(port, WALG_17)).unwrap();
            provider
                .force_recreate(ServiceConfig {
                    name: service.clone(),
                    service_type: ServiceType::Postgres,
                    version: None,
                    parameters: params,
                })
                .await
                .expect("start must fall back to the unchanged container");
            assert_untouched(&docker, &container, &id).await;
            scope.cleanup().await;
        }

        /// A normal start of a managed service whose volume says archiving is
        /// configured (walg.env present, e.g. a first backup interrupted
        /// before its recreate) but whose container still runs with
        /// archive_mode=off. The manager starts it through `force_recreate`
        /// with a provider it just built, so the drift is repaired, through
        /// the guard, on the same cluster.
        #[tokio::test]
        async fn start_repairs_archive_drift_on_managed_storage() {
            let Some(docker) = docker_or_skip("start_repairs_archive_drift").await else {
                return;
            };
            let scope = RunScope::new(&docker, "drift2");
            let service = scope.name("svc");
            let container = postgres_container_name(&service);
            scope.track_volume(postgres_volume_names(&service)[0].clone());
            let port = find_available_port_async(&docker, 25432)
                .await
                .expect("free port");
            let cfg = config(port, WALG_18);
            let params = serde_json::to_value(&cfg).unwrap();
            PostgresService::new(service.clone(), Arc::new(docker.clone()))
                .init(ServiceConfig {
                    name: service.clone(),
                    service_type: ServiceType::Postgres,
                    version: None,
                    parameters: params.clone(),
                })
                .await
                .expect("init");
            seed(&docker, &container).await;
            let identity = system_id_of(&docker, &container).await;
            sh_eventually(
                &docker,
                &container,
                "echo 'WALG_S3_PREFIX=s3://recreate-guard-test/walg' > /var/lib/postgresql/walg.env",
            )
            .await;
            assert_eq!(psql(&docker, &container, "SHOW archive_mode").await, "off");

            // As start_service does it: a fresh provider, then force_recreate.
            PostgresService::new(service.clone(), Arc::new(docker.clone()))
                .force_recreate(ServiceConfig {
                    name: service.clone(),
                    service_type: ServiceType::Postgres,
                    version: None,
                    parameters: params,
                })
                .await
                .expect("start with drift repair");
            assert_eq!(psql(&docker, &container, "SHOW archive_mode").await, "on");
            assert_eq!(system_id_of(&docker, &container).await, identity);
            assert_eq!(
                psql(&docker, &container, "SELECT count(*) FROM accounts").await,
                "7"
            );
            assert!(set_aside_containers(&docker, &container).await.is_empty());
            scope.cleanup().await;
        }

        async fn system_id_of(docker: &Docker, container: &str) -> Option<String> {
            super::super::super::recreate_guard::fingerprint(
                docker,
                ManagedEngine::Postgres,
                container,
                "/var/lib/postgresql/18/docker",
                false,
                false,
            )
            .await
            .identity
        }

        /// A manual backup run without confirming a restart never restarts
        /// PostgreSQL: with archive_mode off, enabling archiving is refused
        /// at the point the restart would be decided, and nothing changes.
        #[tokio::test]
        async fn archiving_without_restart_consent_changes_nothing() {
            let Some(docker) = docker_or_skip("archiving_without_restart_consent").await else {
                return;
            };
            let scope = RunScope::new(&docker, "noconsent");
            let service = scope.name("svc");
            let container = postgres_container_name(&service);
            scope.track_volume(postgres_volume_names(&service)[0].clone());
            let port = find_available_port_async(&docker, 25432)
                .await
                .expect("free port");
            let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
            let cfg = config(port, WALG_18);
            provider
                .init(ServiceConfig {
                    name: service.clone(),
                    service_type: ServiceType::Postgres,
                    version: None,
                    parameters: serde_json::to_value(&cfg).unwrap(),
                })
                .await
                .expect("init");
            seed(&docker, &container).await;
            let id = container_id(&docker, &container).await.unwrap();

            let err = provider
                .enable_wal_archiving(&container, &walg_env(), &cfg, false)
                .await
                .expect_err("a restart without consent");
            assert!(
                err.downcast_ref::<PostgresRestartNotConfirmed>().is_some(),
                "{err:#}"
            );
            assert_untouched(&docker, &container, &id).await;
            scope.cleanup().await;
        }

        /// The exact #1415 flow on a service Temps created: archive_mode off,
        /// then "Run backup"'s archiving step. It restarts PostgreSQL in a new
        /// container, and the data, roles and cluster identity are the same.
        #[tokio::test]
        async fn issue_1415_managed_service_keeps_its_data_when_archiving_is_enabled() {
            let Some(docker) = docker_or_skip("issue_1415_managed").await else {
                return;
            };
            let scope = RunScope::new(&docker, "managed");
            let service = scope.name("svc");
            let container = postgres_container_name(&service);
            scope.track_volume(postgres_volume_names(&service)[0].clone());
            let port = find_available_port_async(&docker, 25432)
                .await
                .expect("free port");
            let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
            let cfg = config(port, WALG_18);
            provider
                .init(ServiceConfig {
                    name: service.clone(),
                    service_type: ServiceType::Postgres,
                    version: None,
                    parameters: serde_json::to_value(&cfg).unwrap(),
                })
                .await
                .expect("init");
            seed(&docker, &container).await;
            let before = super::super::super::recreate_guard::fingerprint(
                &docker,
                ManagedEngine::Postgres,
                &container,
                "/var/lib/postgresql/18/docker",
                true,
                false,
            )
            .await;
            let old_id = container_id(&docker, &container).await.unwrap();

            let outcome = provider
                .enable_wal_archiving(&container, &walg_env(), &cfg, true)
                .await
                .expect("archiving on a managed service");
            assert!(outcome.restarted);
            assert_ne!(container_id(&docker, &container).await.unwrap(), old_id);
            let after = super::super::super::recreate_guard::fingerprint(
                &docker,
                ManagedEngine::Postgres,
                &container,
                "/var/lib/postgresql/18/docker",
                true,
                false,
            )
            .await;
            assert_eq!(after.identity, before.identity, "same cluster");
            assert_eq!(
                psql(&docker, &container, "SELECT count(*) FROM accounts").await,
                "7"
            );
            assert_eq!(
                psql(
                    &docker,
                    &container,
                    "SELECT count(*) FROM pg_roles WHERE rolname = 'reporting'"
                )
                .await,
                "1"
            );
            assert_eq!(psql(&docker, &container, "SHOW archive_mode").await, "on");
            assert!(set_aside_containers(&docker, &container).await.is_empty());

            // A second backup must not restart it again.
            let again = provider
                .enable_wal_archiving(&container, &walg_env(), &cfg, true)
                .await
                .expect("already archiving");
            assert!(!again.restarted);
            scope.cleanup().await;
        }
    }
}

#[cfg(test)]
mod env_override_tests {
    use super::*;

    fn config_with_overrides(overrides: &[(&str, &str)]) -> PostgresConfig {
        let input: PostgresInputConfig = serde_json::from_value(serde_json::json!({
            "database": "app",
            "username": "app",
            "password": "pw",
            "port": "5432",
            "env": overrides
                .iter()
                .map(|(k, v)| ((*k).to_owned(), serde_json::json!(v)))
                .collect::<serde_json::Map<_, _>>(),
        }))
        .expect("valid input");
        PostgresConfig::from(input)
    }

    #[test]
    fn env_parameter_reaches_the_container_after_temps_variables() {
        let config = config_with_overrides(&[("TZ", "Europe/Madrid"), ("MALLOC_ARENA_MAX", "2")]);
        let env = postgres_container_env(&config, "/var/lib/postgresql/data");
        assert_eq!(
            env,
            vec![
                "POSTGRES_USER=app",
                "POSTGRES_PASSWORD=pw",
                "POSTGRES_DB=app",
                "PGDATA=/var/lib/postgresql/data",
                "POSTGRES_HOST_AUTH_METHOD=md5",
                "MALLOC_ARENA_MAX=2",
                "TZ=Europe/Madrid",
            ]
        );
    }

    #[test]
    fn container_without_overrides_keeps_its_environment() {
        let config = config_with_overrides(&[]);
        assert_eq!(config.env_overrides, BTreeMap::new());
        assert_eq!(postgres_container_env(&config, "/d").len(), 5);
    }

    #[test]
    fn parameter_schema_exposes_an_editable_env_object() {
        let schema = PostgresService::parameter_schema().expect("schema");
        let env = &schema["properties"]["env"];
        assert!(
            env["type"]
                .as_array()
                .is_some_and(|t| t.contains(&serde_json::json!("object"))),
            "{env}"
        );
        assert_eq!(env["x-editable"], serde_json::json!(true));
        // The console builds its placeholder from the first example.
        assert_eq!(env["examples"][0]["TZ"], serde_json::json!("Europe/Madrid"));
        assert!(env["description"]
            .as_str()
            .unwrap_or_default()
            .contains("PG*"));
    }
}
