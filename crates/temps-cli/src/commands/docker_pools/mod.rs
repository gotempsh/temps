// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Docker's address pools: how many networks this host can create.
//!
//! Every sandbox and workspace Temps starts gets a Docker network of its own.
//! Docker's built-in pools give a host 31 bridge networks (one `/16` each from
//! `172.17.0.0/16` to `172.31.0.0/16`, and sixteen `/20`s from
//! `192.168.0.0/16`), so a busy server fails with "all predefined address
//! pools have been fully subnetted" and cannot start more. The scarce thing is
//! the number of networks, not addresses, so [`TEMPS_POOL_BASE`] is cut into
//! `/24`s: room for 1024 networks.
//!
//! `temps setup` and `temps join` add the pool to `daemon.json` (keeping every
//! other key, with a backup, never over an existing `default-address-pools`),
//! and `temps doctor` reports a host still on the built-in pools and offers
//! the same change. Docker reads the file only when it starts, so it is
//! restarted only when it runs no containers or the person agreed: a restart
//! stops every container on the host for a moment. Networks that already
//! exist keep their subnets; only networks created afterwards use the pool.

use std::io::IsTerminal;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ipnet::Ipv4Net;

#[cfg(test)]
mod tests;

/// The range Docker hands networks out of: `10.204.0.0/14`
/// (`10.204.0.0`–`10.207.255.255`).
///
/// Chosen to overlap nothing Temps itself addresses, so a Docker network can
/// never shadow a route Temps needs:
/// - the WireGuard mesh, `10.201.0.0/16` (`temps_network::mesh::DEFAULT_MESH_CIDR`);
/// - the cluster compute pool, `10.202.0.0/16`
///   (`temps_entities::network_config::DEFAULT_COMPUTE_POOL_CIDR`), and the
///   pre-ADR 056 pool `172.20.0.0/16`;
/// - the standalone WireGuard subnet, `10.100.0.0/24` (`temps_wireguard::DEFAULT_WG_SUBNET`);
/// - carrier-grade NAT `100.64.0.0/10` (Tailscale and similar overlays).
///
/// It also leaves `10.203.0.0/16` free next to the mesh and compute pools,
/// and stays clear of the `10.0`–`10.10` ranges most cloud VPCs and LANs
/// default to. The test `the_pool_overlaps_no_range_temps_uses` keeps this
/// true when one of those defaults moves. An operator who sets the mesh or
/// compute pool inside this range by hand must choose another Docker pool.
pub const TEMPS_POOL_BASE: Ipv4Net = Ipv4Net::new_assert(Ipv4Addr::new(10, 204, 0, 0), 14);

/// Prefix length of each network Docker creates from [`TEMPS_POOL_BASE`]:
/// a `/24` holds 254 containers, far more than any one network has.
pub const TEMPS_POOL_SIZE: u8 = 24;

/// Below this many networks left, `temps doctor` warns.
pub const MIN_FREE_NETWORKS: u64 = 256;

/// Where Docker reads its configuration unless `dockerd --config-file` says
/// otherwise.
pub const DEFAULT_DAEMON_JSON: &str = "/etc/docker/daemon.json";

/// The key this module adds.
const POOLS_KEY: &str = "default-address-pools";

/// How long `dockerd --validate` may take.
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `systemctl restart docker` may take (it waits for containers to
/// stop, up to their stop timeouts).
const RESTART_TIMEOUT: Duration = Duration::from_secs(180);
/// How long Docker may take to answer again after the restart returned.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// Each Docker API call made here.
const API_TIMEOUT: Duration = Duration::from_secs(10);

/// One entry of `default-address-pools`: `base` cut into networks of prefix
/// length `size`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressPool {
    pub base: Ipv4Net,
    pub size: u8,
}

impl AddressPool {
    pub const fn new(base: Ipv4Net, size: u8) -> Self {
        Self { base, size }
    }

    /// How many networks the pool holds; 0 for a size Docker would refuse.
    pub fn capacity(&self) -> u64 {
        let prefix = self.base.prefix_len();
        if self.size < prefix || self.size > 32 {
            return 0;
        }
        1u64 << (self.size - prefix)
    }
}

impl std::fmt::Display for AddressPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} in /{}s", self.base, self.size)
    }
}

/// The pool Temps adds.
pub const TEMPS_POOL: AddressPool = AddressPool::new(TEMPS_POOL_BASE, TEMPS_POOL_SIZE);

/// Docker's pools when `default-address-pools` is not set: 15 `/16`s from
/// `172.17.0.0/16` to `172.31.0.0/16`, and `192.168.0.0/16` in `/20`s.
pub fn built_in_pools() -> Vec<AddressPool> {
    let mut pools: Vec<AddressPool> = (17..=31)
        .map(|octet| AddressPool::new(Ipv4Net::new_assert(Ipv4Addr::new(172, octet, 0, 0), 16), 16))
        .collect();
    pools.push(AddressPool::new(
        Ipv4Net::new_assert(Ipv4Addr::new(192, 168, 0, 0), 16),
        20,
    ));
    pools
}

/// Why the address pool could not be checked or configured.
#[derive(Debug, thiserror::Error)]
pub enum DockerPoolsError {
    #[error("cannot read the Docker daemon configuration {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "the Docker daemon configuration {path} is not valid JSON ({reason}); it was left \
         unchanged. Fix it, then run `sudo temps doctor docker-pools --fix`"
    )]
    InvalidJson { path: PathBuf, reason: String },
    #[error(
        "the Docker daemon configuration {path} holds a JSON {found}, not an object; it was \
         left unchanged"
    )]
    NotAnObject { path: PathBuf, found: &'static str },
    #[error("cannot back up the Docker daemon configuration {path} to {backup}: {source}")]
    Backup {
        path: PathBuf,
        backup: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot write the Docker daemon configuration {path}: {source}{hint}", hint = root_hint(.source))]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "dockerd rejected {path} with `default-address-pools` added ({output}); the previous file was put \
         back and Docker was not restarted"
    )]
    Rejected { path: PathBuf, output: String },
    #[error(
        "putting back the Docker daemon configuration {path} failed ({source}); restore it by \
         hand{from}",
        from = restore_hint(.backup)
    )]
    Restore {
        path: PathBuf,
        backup: Option<PathBuf>,
        source: std::io::Error,
    },
    #[error(
        "restarting Docker to apply `default-address-pools` from {path} failed: {reason}. {rolled_back}"
    )]
    Restart {
        path: PathBuf,
        reason: String,
        rolled_back: String,
    },
}

fn restore_hint(backup: &Option<PathBuf>) -> String {
    match backup {
        Some(backup) => format!(" from {}", backup.display()),
        None => " by deleting it".to_string(),
    }
}

fn root_hint(source: &std::io::Error) -> &'static str {
    if source.kind() == std::io::ErrorKind::PermissionDenied {
        " (run the command as root, for example with sudo)"
    } else {
        ""
    }
}

/// What merging the pool into a `daemon.json` came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// The file already sets `default-address-pools`: left alone.
    AlreadySet,
    /// The new file contents.
    Updated(String),
}

/// The JSON entry added, as text.
fn pool_entry() -> String {
    format!(
        "\"{POOLS_KEY}\": [{{ \"base\": \"{}\", \"size\": {} }}]",
        TEMPS_POOL_BASE, TEMPS_POOL_SIZE
    )
}

/// Add [`TEMPS_POOL`] to the `daemon.json` text `contents` read from `path`.
///
/// An empty file is a new one. Any other content must be a JSON object, or
/// nothing is written. The entry is inserted as text right after the opening
/// brace, so every other key keeps its place, value and formatting.
pub fn merge_pool(path: &Path, contents: &str) -> Result<Merge, DockerPoolsError> {
    if contents.trim().is_empty() {
        return Ok(Merge::Updated(format!("{{\n  {}\n}}\n", pool_entry())));
    }
    let parsed: serde_json::Value =
        serde_json::from_str(contents).map_err(|error| DockerPoolsError::InvalidJson {
            path: path.to_path_buf(),
            reason: error.to_string(),
        })?;
    let serde_json::Value::Object(map) = &parsed else {
        return Err(DockerPoolsError::NotAnObject {
            path: path.to_path_buf(),
            found: json_kind(&parsed),
        });
    };
    if map.contains_key(POOLS_KEY) {
        return Ok(Merge::AlreadySet);
    }
    if map.is_empty() {
        return Ok(Merge::Updated(format!("{{\n  {}\n}}\n", pool_entry())));
    }
    // A JSON object's first non-whitespace character is its brace.
    let Some(brace) = contents.find('{') else {
        return Ok(Merge::Updated(serialized_with_pool(map)));
    };
    let after = &contents[brace + 1..];
    let gap_len = after.len() - after.trim_start().len();
    let gap = &after[..gap_len];
    let inserted = match gap.rfind('\n') {
        // Pretty-printed: a line of its own, indented like the next key.
        Some(newline) => format!("\n{}{},", &gap[newline + 1..], pool_entry()),
        None => format!("{}, ", pool_entry()),
    };
    let mut merged = String::with_capacity(contents.len() + inserted.len());
    merged.push_str(&contents[..=brace]);
    merged.push_str(&inserted);
    merged.push_str(after);
    // Belt and braces: the text edit must parse back to the same keys plus
    // the pool. It always does for a valid object; if not, rewrite the file
    // from the parsed value instead (formatting lost, content kept).
    match serde_json::from_str::<serde_json::Value>(&merged) {
        Ok(serde_json::Value::Object(check))
            if check.len() == map.len() + 1
                && map.iter().all(|(key, value)| check.get(key) == Some(value)) =>
        {
            Ok(Merge::Updated(merged))
        }
        _ => Ok(Merge::Updated(serialized_with_pool(map))),
    }
}

fn serialized_with_pool(map: &serde_json::Map<String, serde_json::Value>) -> String {
    let mut map = map.clone();
    map.insert(
        POOLS_KEY.to_string(),
        serde_json::json!([{ "base": TEMPS_POOL_BASE.to_string(), "size": TEMPS_POOL_SIZE }]),
    );
    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .unwrap_or_else(|_| format!("{{\n  {}\n}}", pool_entry()));
    text.push('\n');
    text
}

fn json_kind(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// What [`write_pool`] did to the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// It already set `default-address-pools`; nothing was written.
    AlreadySet,
    /// The pool was added. `backup` holds the previous file, when there was one.
    Written { backup: Option<PathBuf> },
}

/// Add [`TEMPS_POOL`] to the `daemon.json` at `path`, creating it (and its
/// directory) when missing. An existing file is first copied to
/// `<name>.temps-backup-<UTC time>` beside it, and the new one replaces it
/// atomically with the same permissions, so a failure at any point leaves
/// the previous file in place. Invalid JSON is refused without writing.
pub fn write_pool(path: &Path) -> Result<WriteOutcome, DockerPoolsError> {
    let (contents, existed) = match std::fs::read_to_string(path) {
        Ok(contents) => (contents, true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(source) => {
            return Err(DockerPoolsError::Read {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    let merged = match merge_pool(path, &contents)? {
        Merge::AlreadySet => return Ok(WriteOutcome::AlreadySet),
        Merge::Updated(merged) => merged,
    };
    let write_error = |source| DockerPoolsError::Write {
        path: path.to_path_buf(),
        source,
    };
    let backup = if existed {
        let backup = backup_path(path, chrono::Utc::now());
        let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
        create_exclusive(&backup, contents.as_bytes(), permissions).map_err(|source| {
            DockerPoolsError::Backup {
                path: path.to_path_buf(),
                backup: backup.clone(),
                source,
            }
        })?;
        Some(backup)
    } else {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(write_error)?;
        }
        None
    };
    replace_file(path, merged.as_bytes()).map_err(write_error)?;
    Ok(WriteOutcome::Written { backup })
}

/// `<path>.temps-backup-<YYYYMMDDTHHMMSSZ>`.
pub fn backup_path(path: &Path, now: chrono::DateTime<chrono::Utc>) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "daemon.json".to_string());
    path.with_file_name(format!(
        "{name}.temps-backup-{}",
        now.format("%Y%m%dT%H%M%SZ")
    ))
}

/// Write `bytes` to a temporary file beside `path`, flush it, and rename it
/// over `path`, keeping `path`'s permissions (0644 for a new file).
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "daemon.json".to_string());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let temporary =
        path.with_file_name(format!(".{name}.temps-tmp-{}-{nanos}", std::process::id()));
    let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    create_exclusive(&temporary, bytes, permissions)?;
    let result = std::fs::rename(&temporary, path);
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Create `path` with `bytes`, flushed to disk, failing if anything already
/// exists there. `create_new` is `O_CREAT | O_EXCL`, which also refuses a
/// symlink (even a dangling one), so a link planted at the name can never
/// redirect the write to another file.
fn create_exclusive(
    path: &Path,
    bytes: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    use std::io::Write;
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        match permissions {
            Some(permissions) => std::fs::set_permissions(path, permissions),
            None => set_world_readable(path),
        }
    })();
    if let Err(error) = &result {
        // Only remove what this call created.
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(path);
        }
    }
    result
}

#[cfg(unix)]
fn set_world_readable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
}

#[cfg(not(unix))]
fn set_world_readable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Put the previous `daemon.json` back: the backup when there was a file,
/// else remove the one [`write_pool`] created.
pub fn restore(path: &Path, backup: Option<&Path>) -> Result<(), DockerPoolsError> {
    let result = match backup {
        Some(backup) => std::fs::read(backup).and_then(|bytes| replace_file(path, &bytes)),
        None => std::fs::remove_file(path),
    };
    result.map_err(|source| DockerPoolsError::Restore {
        path: path.to_path_buf(),
        backup: backup.map(Path::to_path_buf),
        source,
    })
}

/// The `--config-file` a running `dockerd` was started with, from its
/// argument list (`argv[0]` first).
pub fn config_file_from_args(args: &[String]) -> Option<PathBuf> {
    let program = args.first()?;
    if Path::new(program).file_name()? != "dockerd" {
        return None;
    }
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        if let Some(value) = arg.strip_prefix("--config-file=") {
            return Some(PathBuf::from(value));
        }
        if arg == "--config-file" {
            return rest.next().map(PathBuf::from);
        }
    }
    None
}

/// Whether a `dockerd` started with `args`, whose `daemon.json` lists
/// `config_hosts` under `hosts`, listens on the Unix socket `socket`. Its
/// hosts come from `-H`/`--host`, else from `hosts` (Docker refuses both at
/// once), else it listens on the default socket; `fd://` is systemd's
/// socket activation of that same default socket.
pub fn serves_socket(args: &[String], config_hosts: &[String], socket: &str) -> bool {
    fn normalize(path: &str) -> &str {
        path.strip_prefix("/var").unwrap_or(path)
    }
    let mut hosts = Vec::new();
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        if let Some(value) = arg
            .strip_prefix("--host=")
            .or_else(|| arg.strip_prefix("-H="))
        {
            hosts.push(value.to_string());
        } else if arg == "-H" || arg == "--host" {
            if let Some(value) = rest.next() {
                hosts.push(value.clone());
            }
        } else if let Some(value) = arg.strip_prefix("-H").filter(|value| !value.is_empty()) {
            hosts.push(value.to_string());
        }
    }
    if hosts.is_empty() {
        hosts.extend(config_hosts.iter().cloned());
    }
    let default = normalize(DEFAULT_SOCKET);
    let wanted = normalize(socket);
    if hosts.is_empty() {
        return wanted == default;
    }
    hosts.iter().any(|host| {
        host == "fd://" && wanted == default
            || host
                .strip_prefix("unix://")
                .is_some_and(|path| normalize(path) == wanted)
    })
}

/// The `hosts` a `daemon.json` lists; none for a file without them or one
/// that is not valid JSON.
pub fn hosts_in_config(contents: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(contents)
        .ok()
        .and_then(|value| {
            value
                .get("hosts")
                .and_then(|hosts| hosts.as_array())
                .cloned()
        })
        .unwrap_or_default()
        .iter()
        .filter_map(|host| host.as_str().map(str::to_string))
        .collect()
}

/// Docker's default socket.
const DEFAULT_SOCKET: &str = "/var/run/docker.sock";

/// The Docker daemon systemd runs as `docker.service`: the one
/// `systemctl restart docker` restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemDaemon {
    pub pid: u32,
    /// Its argument list, `argv[0]` first.
    pub args: Vec<String>,
}

impl SystemDaemon {
    /// The `daemon.json` it reads: its `--config-file`, else
    /// [`DEFAULT_DAEMON_JSON`]. The arguments are root's (systemd's unit),
    /// never another user's process.
    pub fn config_path(&self) -> PathBuf {
        config_file_from_args(&self.args).unwrap_or_else(|| PathBuf::from(DEFAULT_DAEMON_JSON))
    }

    /// Whether this daemon listens on the Unix socket `socket`, from its
    /// arguments and the `hosts` of its `daemon.json`.
    pub fn serves(&self, socket: &str) -> bool {
        let config = std::fs::read_to_string(self.config_path()).unwrap_or_default();
        serves_socket(&self.args, &hosts_in_config(&config), socket)
    }
}

/// Find the `dockerd` that is systemd's `docker.service` main process,
/// owned by root. Only that daemon is ever configured or restarted: a
/// process another user named `dockerd` is never consulted.
pub async fn system_daemon() -> Result<SystemDaemon, String> {
    let run = tokio::process::Command::new("systemctl")
        .args(["show", "docker.service", "--property=MainPID", "--value"])
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(API_TIMEOUT, run)
        .await
        .map_err(|_| "systemctl did not answer about docker.service".to_string())?
        .map_err(|error| format!("could not ask systemd about docker.service: {error}"))?;
    let pid: u32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    if !output.status.success() || pid == 0 {
        return Err("Docker is not running as systemd's docker.service".to_string());
    }
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let comm = std::fs::read_to_string(proc_dir.join("comm")).unwrap_or_default();
    if comm.trim() != "dockerd" {
        return Err(format!(
            "docker.service's main process ({pid}) is not dockerd"
        ));
    }
    if !owned_by_root(&proc_dir) {
        return Err(format!(
            "docker.service's main process ({pid}) does not run as root"
        ));
    }
    let cmdline = std::fs::read(proc_dir.join("cmdline"))
        .map_err(|error| format!("cannot read the arguments of dockerd ({pid}): {error}"))?;
    let args = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    Ok(SystemDaemon { pid, args })
}

#[cfg(unix)]
fn owned_by_root(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.uid() == 0)
}

#[cfg(not(unix))]
fn owned_by_root(_path: &Path) -> bool {
    false
}

/// What `dockerd --validate` said about a configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Validation {
    Accepted,
    /// The daemon's own reason.
    Rejected(String),
    /// No `dockerd` here, or one older than Docker 23 without `--validate`.
    Unavailable,
}

/// Classify `dockerd --validate`'s exit status and output.
pub fn classify_validation(success: bool, output: &str) -> Validation {
    if success {
        return Validation::Accepted;
    }
    let output = output.trim();
    if output.contains("unknown flag") || output.contains("flag provided but not defined") {
        return Validation::Unavailable;
    }
    let mut reason: String = output.chars().take(400).collect();
    if reason.is_empty() {
        reason = "no reason given".to_string();
    }
    Validation::Rejected(reason)
}

/// Ask the installed `dockerd` whether it would start with `path`.
async fn validate(path: &Path) -> Validation {
    let run = tokio::process::Command::new("dockerd")
        .arg("--validate")
        .arg("--config-file")
        .arg(path)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(VALIDATE_TIMEOUT, run).await {
        Ok(Ok(output)) => {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            classify_validation(output.status.success(), &text)
        }
        Ok(Err(_)) | Err(_) => Validation::Unavailable,
    }
}

/// Whether to restart Docker after the pool is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartChoice {
    /// The person asked for it (`--restart-docker`).
    Requested,
    /// Docker has no containers, so a restart stops nothing.
    NoContainers,
    /// Ask on the terminal.
    Ask,
    /// Leave Docker running; the pool applies at its next restart.
    Leave,
}

/// `containers` is Docker's count of containers (running or not);
/// `restart_unasked_when_empty` lets a Docker without any be restarted
/// without asking (install and join, never doctor).
pub fn restart_choice(
    requested: bool,
    containers: Option<i64>,
    restart_unasked_when_empty: bool,
    interactive: bool,
) -> RestartChoice {
    if requested {
        RestartChoice::Requested
    } else if restart_unasked_when_empty && containers == Some(0) {
        RestartChoice::NoContainers
    } else if interactive {
        RestartChoice::Ask
    } else {
        RestartChoice::Leave
    }
}

/// What Docker reports about its pools and networks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DockerPoolState {
    /// The IPv4 pools Docker was configured with; empty for the built-in ones.
    pub configured: Vec<AddressPool>,
    /// Containers on the host, running or not.
    pub containers: Option<i64>,
    /// Rootless Docker, which reads its own `daemon.json`.
    pub rootless: bool,
    /// IPv4 subnets of every Docker network.
    pub subnets: Vec<Ipv4Net>,
}

/// Parse Docker's `DefaultAddressPools`, keeping the IPv4 ones.
pub fn parse_pools(pools: &[bollard::models::SystemInfoDefaultAddressPools]) -> Vec<AddressPool> {
    pools
        .iter()
        .filter_map(|pool| {
            let base: Ipv4Net = pool.base.as_deref()?.parse().ok()?;
            let size = u8::try_from(pool.size?).ok()?;
            Some(AddressPool::new(base, size))
        })
        .collect()
}

/// Ask Docker for its pools, container count and network subnets.
pub async fn inspect(docker: &bollard::Docker) -> Result<DockerPoolState, String> {
    let info = tokio::time::timeout(API_TIMEOUT, docker.info())
        .await
        .map_err(|_| format!("Docker did not answer within {}s", API_TIMEOUT.as_secs()))?
        .map_err(|error| format!("could not read Docker's info: {error}"))?;
    let networks = tokio::time::timeout(
        API_TIMEOUT,
        docker.list_networks(None::<bollard::query_parameters::ListNetworksOptions>),
    )
    .await
    .map_err(|_| {
        format!(
            "Docker did not list its networks within {}s",
            API_TIMEOUT.as_secs()
        )
    })?
    .map_err(|error| format!("could not list Docker's networks: {error}"))?;
    let subnets = networks
        .iter()
        .filter_map(|network| network.ipam.as_ref()?.config.as_ref())
        .flatten()
        .filter_map(|config| config.subnet.as_deref()?.parse::<Ipv4Net>().ok())
        .collect();
    Ok(DockerPoolState {
        configured: parse_pools(info.default_address_pools.as_deref().unwrap_or_default()),
        containers: info.containers,
        rootless: info
            .security_options
            .unwrap_or_default()
            .iter()
            .any(|option| option.contains("name=rootless")),
        subnets,
    })
}

/// How many networks Docker can still create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolAssessment {
    /// Docker runs on its built-in pools.
    pub built_in: bool,
    pub capacity: u64,
    /// Networks whose subnet lies in one of the pools.
    pub used: u64,
    pub free: u64,
}

impl PoolAssessment {
    /// Enough room: configured pools with at least [`MIN_FREE_NETWORKS`] left.
    pub fn healthy(&self) -> bool {
        !self.built_in && self.free >= MIN_FREE_NETWORKS
    }

    /// One line for `temps doctor`. `pending` is set when `daemon.json`
    /// already has `default-address-pools` but Docker has not restarted yet.
    pub fn message(&self, pending: Option<&Path>) -> String {
        let room = format!(
            "{} network{} left of {} ({} in use)",
            self.free,
            plural(self.free),
            self.capacity,
            self.used
        );
        if self.healthy() {
            return room;
        }
        let why = if self.built_in {
            format!(
                "Docker uses its built-in address pools: {room}. Every sandbox and workspace \
                 gets its own network, so a busy server runs out (\"all predefined address \
                 pools have been fully subnetted\")"
            )
        } else {
            format!(
                "Docker's address pools are nearly full: {room}. When they run out, sandboxes \
                 and workspaces cannot start"
            )
        };
        match pending {
            Some(path) => format!(
                "{why}. {} already sets `{POOLS_KEY}`; Docker applies it when it restarts \
                 (`sudo systemctl restart docker`, which stops every container on this host for \
                 a moment)",
                path.display()
            ),
            None if self.built_in => format!(
                "{why}. Fix: `sudo temps doctor docker-pools --fix` adds {TEMPS_POOL} (room for \
                 {} networks) to daemon.json",
                TEMPS_POOL.capacity()
            ),
            None => format!(
                "{why}. Give Docker a larger `{POOLS_KEY}` range in daemon.json, or remove \
                 networks that are no longer used (`docker network prune`)"
            ),
        }
    }
}

fn plural(count: u64) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// Count the networks Docker's pools can still hand out, given the subnets
/// of the networks that exist.
pub fn assess(configured: &[AddressPool], subnets: &[Ipv4Net]) -> PoolAssessment {
    let built_in = configured.is_empty();
    let pools = if built_in {
        built_in_pools()
    } else {
        configured.to_vec()
    };
    let capacity: u64 = pools.iter().map(AddressPool::capacity).sum();
    let used: u64 = pools.iter().map(|pool| used_blocks(pool, subnets)).sum();
    PoolAssessment {
        built_in,
        capacity,
        used,
        free: capacity.saturating_sub(used),
    }
}

/// How many of `pool`'s networks the `subnets` take: every pool-sized block
/// a subnet overlaps, each counted once. A subnet larger than the pool's
/// network size takes every block it covers; one covering the whole pool
/// takes all of them.
fn used_blocks(pool: &AddressPool, subnets: &[Ipv4Net]) -> u64 {
    if pool.capacity() == 0 {
        return 0;
    }
    let base = u64::from(u32::from(pool.base.network()));
    let end = u64::from(u32::from(pool.base.broadcast())) + 1;
    let shift = 32 - u32::from(pool.size);
    let mut spans: Vec<(u64, u64)> = subnets
        .iter()
        .filter_map(|subnet| {
            let start = u64::from(u32::from(subnet.network())).max(base);
            let stop = (u64::from(u32::from(subnet.broadcast())) + 1).min(end);
            (start < stop).then(|| ((start - base) >> shift, ((stop - 1 - base) >> shift) + 1))
        })
        .collect();
    spans.sort_unstable();
    let mut used = 0;
    let mut reached = 0;
    for (first, past) in spans {
        let first = first.max(reached);
        if past > first {
            used += past - first;
            reached = past;
        }
    }
    used
}

/// Whether `daemon.json` at `path` sets `default-address-pools` (readable,
/// valid JSON, key present).
pub fn file_sets_pools(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|value| value.get(POOLS_KEY).is_some())
}

/// How [`ensure`] may restart Docker.
#[derive(Debug, Clone, Copy)]
pub struct EnsureOptions {
    /// The person asked for a restart (`--restart-docker`).
    pub restart_requested: bool,
    /// A Docker without containers may be restarted without asking.
    pub restart_unasked_when_empty: bool,
    /// A terminal is there to ask on.
    pub interactive: bool,
}

/// What [`ensure`] found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ensured {
    /// Nothing was checked or changed, and why.
    Skipped(String),
    /// Docker already runs with these pools; left as they are.
    AlreadyConfigured(Vec<AddressPool>),
    /// `path` sets the pool (`written` when this run added it, with the
    /// backup of the previous file) and Docker applies it at its next restart.
    PendingRestart {
        path: PathBuf,
        written: Option<Option<PathBuf>>,
    },
    /// The pool was written to `path` (when `written`) and Docker restarted
    /// with it.
    Applied {
        path: PathBuf,
        written: Option<Option<PathBuf>>,
        reason: RestartChoice,
    },
}

impl Ensured {
    /// What to tell the person, in one paragraph.
    pub fn describe(&self) -> String {
        const EXISTING: &str =
            "Existing networks keep their subnets; only networks created from now on use it.";
        let added = |path: &Path, written: &Option<Option<PathBuf>>| match written {
            Some(Some(backup)) => format!(
                "Added `{POOLS_KEY}` ({TEMPS_POOL}, room for {} networks) to {} (previous file \
                 kept as {})",
                TEMPS_POOL.capacity(),
                path.display(),
                backup.display()
            ),
            Some(None) => format!(
                "Created {} with `{POOLS_KEY}` ({TEMPS_POOL}, room for {} networks)",
                path.display(),
                TEMPS_POOL.capacity()
            ),
            None => format!("{} already sets `{POOLS_KEY}`", path.display()),
        };
        match self {
            Ensured::Skipped(reason) => format!("Docker address pools left as they are: {reason}."),
            Ensured::AlreadyConfigured(pools) => format!(
                "Docker already sets `{POOLS_KEY}` ({}); left as it is.",
                pools
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Ensured::PendingRestart { path, written } => format!(
                "{}. Docker applies it when it restarts, which stops every container on this \
                 host for a moment: run `sudo systemctl restart docker` when that is acceptable \
                 (or `sudo temps doctor docker-pools --fix --restart-docker`). {EXISTING}",
                added(path, written)
            ),
            Ensured::Applied {
                path,
                written,
                reason,
            } => {
                let why = match reason {
                    RestartChoice::NoContainers => " (it ran no containers)",
                    RestartChoice::Requested | RestartChoice::Ask | RestartChoice::Leave => "",
                };
                format!(
                    "{}, and restarted Docker{why}, which now uses it. {EXISTING}",
                    added(path, written)
                )
            }
        }
    }
}

/// Make sure the local Docker hands out networks from [`TEMPS_POOL`]:
/// leave a configured pool alone, else add it to `daemon.json` (validated
/// with `dockerd --validate` when available, the previous file put back if
/// rejected) and restart Docker as [`restart_choice`] decides, asking with
/// `confirm_restart` when it says so. Linux only, and only for the Docker
/// on this machine.
pub async fn ensure(
    options: EnsureOptions,
    confirm_restart: &dyn Fn() -> bool,
) -> Result<Ensured, DockerPoolsError> {
    if !cfg!(target_os = "linux") {
        return Ok(Ensured::Skipped(
            "Docker's daemon.json is only configured on Linux".to_string(),
        ));
    }
    let endpoint = crate::docker_context::docker_endpoint();
    if !endpoint.host.starts_with("unix://") {
        return Ok(Ensured::Skipped(format!(
            "Docker at {} is not on this machine",
            endpoint.host
        )));
    }
    let docker = match bollard::Docker::connect_with_defaults() {
        Ok(docker) => docker,
        Err(error) => {
            return Ok(Ensured::Skipped(format!(
                "cannot connect to Docker at {}: {error}",
                endpoint.host
            )))
        }
    };
    let state = match inspect(&docker).await {
        Ok(state) => state,
        Err(reason) => return Ok(Ensured::Skipped(reason)),
    };
    if !state.configured.is_empty() {
        return Ok(Ensured::AlreadyConfigured(state.configured));
    }
    if state.rootless {
        return Ok(Ensured::Skipped(
            "rootless Docker reads its own daemon.json (~/.config/docker/daemon.json); add \
             `default-address-pools` there"
                .to_string(),
        ));
    }
    // Only the daemon systemd runs as docker.service, and only when it is
    // the one behind the socket just inspected: that is the daemon whose
    // configuration is edited and the one `systemctl restart docker`
    // restarts, so the container count above is the right one.
    let daemon = match system_daemon().await {
        Ok(daemon) => daemon,
        Err(reason) => return Ok(Ensured::Skipped(reason)),
    };
    let socket = endpoint.host.trim_start_matches("unix://");
    if !daemon.serves(socket) {
        return Ok(Ensured::Skipped(format!(
            "Docker at {} is not the daemon systemd runs as docker.service",
            endpoint.host
        )));
    }
    let path = daemon.config_path();
    let written = match write_pool(&path)? {
        WriteOutcome::AlreadySet => None,
        WriteOutcome::Written { backup } => Some(backup),
    };
    if let Some(backup) = &written {
        match validate(&path).await {
            Validation::Accepted | Validation::Unavailable => {}
            Validation::Rejected(output) => {
                restore(&path, backup.as_deref())?;
                return Err(DockerPoolsError::Rejected { path, output });
            }
        }
    }
    let choice = restart_choice(
        options.restart_requested,
        state.containers,
        options.restart_unasked_when_empty,
        options.interactive,
    );
    let restart = match choice {
        RestartChoice::Requested | RestartChoice::NoContainers => true,
        RestartChoice::Ask => confirm_restart(),
        RestartChoice::Leave => false,
    };
    if !restart {
        return Ok(Ensured::PendingRestart { path, written });
    }
    if let Err(reason) = restart_docker(true).await {
        let rolled_back = match &written {
            Some(backup) => match restore(&path, backup.as_deref()) {
                Ok(()) => match restart_docker(false).await {
                    Ok(()) => "The previous daemon.json was put back and Docker started with it."
                        .to_string(),
                    Err(again) => format!(
                        "The previous daemon.json was put back, but Docker did not start with \
                         it either ({again}); see `journalctl -u docker`."
                    ),
                },
                Err(error) => error.to_string(),
            },
            None => {
                "daemon.json was not changed by this run; see `journalctl -u docker`.".to_string()
            }
        };
        return Err(DockerPoolsError::Restart {
            path,
            reason,
            rolled_back,
        });
    }
    Ok(Ensured::Applied {
        path,
        written,
        reason: choice,
    })
}

/// `systemctl restart docker`, then wait until Docker answers (and, with
/// `expect_pools`, reports a configured pool).
async fn restart_docker(expect_pools: bool) -> Result<(), String> {
    let run = tokio::process::Command::new("systemctl")
        .args(["restart", "docker"])
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(RESTART_TIMEOUT, run)
        .await
        .map_err(|_| {
            format!(
                "`systemctl restart docker` did not finish within {}s",
                RESTART_TIMEOUT.as_secs()
            )
        })?
        .map_err(|error| format!("could not run `systemctl restart docker`: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`systemctl restart docker` exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(docker) = bollard::Docker::connect_with_defaults() {
            if let Ok(state) = inspect(&docker).await {
                if expect_pools && state.configured.is_empty() {
                    return Err(
                        "Docker restarted but reports no `default-address-pools`".to_string()
                    );
                }
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "Docker did not answer within {}s of restarting",
                READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Ask a yes/no question on the terminal; anything but yes is no.
pub fn ask(question: &str) -> bool {
    use std::io::Write;
    print!("{question} [y/N] ");
    if std::io::stdout().flush().is_err() {
        return false;
    }
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Whether there is a person at a terminal to ask.
pub fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

/// The question asked before restarting Docker.
pub const RESTART_QUESTION: &str = "Restart Docker now so it uses the new address pool? Every \
     container on this host stops for a moment (containers with a restart policy start again)";
