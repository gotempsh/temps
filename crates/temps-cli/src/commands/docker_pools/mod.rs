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
//! stops every container on the host, and those without a restart policy stay
//! stopped. Networks that already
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
    #[error("dockerd rejects {path} ({output}); {after}", after = rejected_after(.pending))]
    Rejected {
        path: PathBuf,
        output: String,
        /// The file already held the pool, waiting for a restart (otherwise
        /// it is this run's candidate, and `path` was never changed).
        pending: bool,
    },
    #[error(
        "the Docker daemon configuration {path} is a symbolic link; Temps does not edit through \
         it. Add `default-address-pools` to the file it points to"
    )]
    Symlink { path: PathBuf },
    #[error(
        "the Docker daemon configuration {path} changed while Temps was editing it; it was left \
         as the other writer saved it. Run `sudo temps doctor docker-pools --fix` again"
    )]
    Conflict { path: PathBuf },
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

fn rejected_after(pending: &bool) -> &'static str {
    if *pending {
        "Docker was not restarted. Fix the file before Docker next restarts, or it will not start"
    } else {
        "the pool was not added, the file was not changed and Docker was not restarted"
    }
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
    /// The file sets `default-address-pools` to an empty list, which keeps
    /// Docker on its built-in pools: the operator's choice, left alone.
    SetEmpty,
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
    if let Some(pools) = map.get(POOLS_KEY) {
        if pools.as_array().is_some_and(Vec::is_empty) {
            return Ok(Merge::SetEmpty);
        }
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
    /// It sets `default-address-pools` to an empty list; nothing was written.
    SetEmpty,
    /// The pool was added. `backup` holds the previous file, when there was
    /// one; `contents` is what was written, so a rollback can tell whether
    /// someone changed the file since.
    Written {
        backup: Option<PathBuf>,
        contents: String,
    },
}

/// The new `daemon.json`, written beside the live one but not in its place
/// yet, so dockerd can check it first. Its file is removed when it is
/// dropped without being committed, including when the task holding it is
/// cancelled mid-validation.
#[derive(Debug)]
pub struct Candidate {
    /// The file it is meant to replace.
    path: PathBuf,
    /// Where it is written: `.<name>.temps-tmp-<pid>-<nanos>` beside `path`.
    file: PathBuf,
    /// What `path` held when it was read (`None`: it did not exist).
    original: Option<String>,
    contents: String,
    /// The file was renamed over `path`; nothing is left to remove.
    committed: bool,
}

impl Drop for Candidate {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

impl Candidate {
    /// The candidate file, to validate.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Remove the candidate; `path` is left as it was.
    pub fn discard(self) {
        drop(self);
    }

    /// Back the live file up and rename the candidate over it, only if it
    /// still holds what was read (another writer's change is never
    /// overwritten), so a failure at any point leaves the previous file in
    /// place. Keeps the live file's permissions (0644 for a new file).
    pub fn commit(mut self) -> Result<WriteOutcome, DockerPoolsError> {
        let result = self.swap_in();
        // Renamed into place, or removed on drop.
        self.committed = result.is_ok();
        result
    }

    fn swap_in(&self) -> Result<WriteOutcome, DockerPoolsError> {
        let path = self.path.as_path();
        let write_error = |source| DockerPoolsError::Write {
            path: path.to_path_buf(),
            source,
        };
        let backup = match &self.original {
            Some(original) => {
                let backup = backup_path(path, chrono::Utc::now());
                let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
                create_exclusive(&backup, original.as_bytes(), permissions).map_err(|source| {
                    DockerPoolsError::Backup {
                        path: path.to_path_buf(),
                        backup: backup.clone(),
                        source,
                    }
                })?;
                Some(backup)
            }
            None => None,
        };
        let swapped = match holds(path, self.original.as_deref()) {
            Ok(true) => std::fs::rename(&self.file, path).map_err(write_error),
            Ok(false) => Err(DockerPoolsError::Conflict {
                path: path.to_path_buf(),
            }),
            Err(source) => Err(write_error(source)),
        };
        if let Err(error) = swapped {
            // Nothing was replaced, so the copy of the old file is not needed.
            if let Some(backup) = &backup {
                let _ = std::fs::remove_file(backup);
            }
            return Err(error);
        }
        Ok(WriteOutcome::Written {
            backup,
            contents: self.contents.clone(),
        })
    }
}

/// What [`prepare_pool`] found.
#[derive(Debug)]
pub enum Prepared {
    /// The file already sets `default-address-pools`.
    AlreadySet,
    /// The file sets it to an empty list.
    SetEmpty,
    /// The file with the pool added, ready to be checked and put in place.
    Candidate(Candidate),
}

/// Read the `daemon.json` at `path` and write the file with [`TEMPS_POOL`]
/// added as a [`Candidate`] beside it (creating the directory when needed),
/// with the live file's permissions; `path` itself is not touched. Invalid
/// JSON is refused, and so is a symbolic link: replacing it would turn a
/// managed file into a copy that no longer follows it.
pub fn prepare_pool(path: &Path) -> Result<Prepared, DockerPoolsError> {
    if path
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(DockerPoolsError::Symlink {
            path: path.to_path_buf(),
        });
    }
    let original = match std::fs::read_to_string(path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(DockerPoolsError::Read {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    let contents = match merge_pool(path, original.as_deref().unwrap_or_default())? {
        Merge::AlreadySet => return Ok(Prepared::AlreadySet),
        Merge::SetEmpty => return Ok(Prepared::SetEmpty),
        Merge::Updated(merged) => merged,
    };
    let write_error = |source| DockerPoolsError::Write {
        path: path.to_path_buf(),
        source,
    };
    if original.is_none() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(write_error)?;
        }
    }
    let file = temporary_path(path);
    let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    create_exclusive(&file, contents.as_bytes(), permissions).map_err(write_error)?;
    Ok(Prepared::Candidate(Candidate {
        path: path.to_path_buf(),
        file,
        original,
        contents,
        committed: false,
    }))
}

/// Add [`TEMPS_POOL`] to the `daemon.json` at `path`, creating it when
/// missing, without asking dockerd first: [`prepare_pool`], then
/// [`Candidate::commit`].
pub fn write_pool(path: &Path) -> Result<WriteOutcome, DockerPoolsError> {
    match prepare_pool(path)? {
        Prepared::AlreadySet => Ok(WriteOutcome::AlreadySet),
        Prepared::SetEmpty => Ok(WriteOutcome::SetEmpty),
        Prepared::Candidate(candidate) => candidate.commit(),
    }
}

/// Add [`TEMPS_POOL`] to the `daemon.json` at `path` only once `validate`
/// accepts the new file, checked beside it before it replaces the live one,
/// so the file Docker reads is never one it would refuse. A file that
/// already sets the pool (waiting for a restart) is validated as it is. A
/// rejection leaves `path` exactly as it was.
pub async fn stage_pool(
    path: &Path,
    validate: impl AsyncFnOnce(&Path) -> Validation,
) -> Result<WriteOutcome, DockerPoolsError> {
    let rejected = |output, pending| DockerPoolsError::Rejected {
        path: path.to_path_buf(),
        output,
        pending,
    };
    match prepare_pool(path)? {
        Prepared::SetEmpty => Ok(WriteOutcome::SetEmpty),
        Prepared::AlreadySet => match validate(path).await {
            Validation::Rejected(output) => Err(rejected(output, true)),
            Validation::Accepted | Validation::Unavailable => Ok(WriteOutcome::AlreadySet),
        },
        Prepared::Candidate(candidate) => match validate(candidate.file()).await {
            Validation::Rejected(output) => {
                candidate.discard();
                Err(rejected(output, false))
            }
            Validation::Accepted | Validation::Unavailable => candidate.commit(),
        },
    }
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

/// Whether `path` holds `expected` (`None`: does not exist).
fn holds(path: &Path, expected: Option<&str>) -> std::io::Result<bool> {
    match (std::fs::read(path), expected) {
        (Ok(bytes), Some(expected)) => Ok(bytes == expected.as_bytes()),
        (Ok(_), None) => Ok(false),
        (Err(error), None) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        (Err(error), _) => Err(error),
    }
}

/// Write `bytes` to a temporary file beside `path`, flush it, and rename it
/// over `path`, keeping `path`'s permissions (0644 for a new file). Only
/// when `path` still holds `expected` (`None`: still does not exist) right
/// before the rename; `Ok(false)` when it changed, with nothing replaced.
fn replace_file(path: &Path, expected: Option<&str>, bytes: &[u8]) -> std::io::Result<bool> {
    let temporary = temporary_path(path);
    let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    create_exclusive(&temporary, bytes, permissions)?;
    let result = match holds(path, expected) {
        Ok(true) => std::fs::rename(&temporary, path).map(|()| true),
        Ok(false) => Ok(false),
        Err(error) => Err(error),
    };
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// A fresh name beside `path` for a file that will be renamed over it:
/// `.<name>.temps-tmp-<pid>-<nanos>`.
fn temporary_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "daemon.json".to_string());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.temps-tmp-{}-{nanos}", std::process::id()))
}

/// Create `path` with `bytes`, flushed to disk, failing if anything already
/// exists there. `create_new` is `O_CREAT | O_EXCL`, which also refuses a
/// symlink (even a dangling one), so a link planted at the name can never
/// redirect the write to another file. The file is created owner-only and
/// given `permissions` (0644 when `None`) only once its contents are
/// written, so a copy of a private file is never readable by others.
fn create_exclusive(
    path: &Path,
    bytes: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let result = (|| {
        file.write_all(bytes)?;
        match permissions {
            Some(permissions) => file.set_permissions(permissions)?,
            None => set_world_readable(&file)?,
        }
        file.sync_all()
    })();
    drop(file);
    if result.is_err() {
        // Only what this call created: `open` above succeeded.
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(unix)]
fn set_world_readable(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o644))
}

#[cfg(not(unix))]
fn set_world_readable(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

/// Put the previous `daemon.json` back: the backup when there was a file,
/// else remove the one [`write_pool`] created. Only while the file still
/// holds `written` (what this run wrote): a change someone made since is
/// kept, and reported as a [`DockerPoolsError::Conflict`].
pub fn restore(path: &Path, backup: Option<&Path>, written: &str) -> Result<(), DockerPoolsError> {
    let restore_error = |source| DockerPoolsError::Restore {
        path: path.to_path_buf(),
        backup: backup.map(Path::to_path_buf),
        source,
    };
    let replaced = match backup {
        Some(backup) => {
            let previous = std::fs::read(backup).map_err(restore_error)?;
            replace_file(path, Some(written), &previous).map_err(restore_error)?
        }
        None => {
            let unchanged = holds(path, Some(written)).map_err(restore_error)?;
            if unchanged {
                std::fs::remove_file(path).map_err(restore_error)?;
            }
            unchanged
        }
    };
    if replaced {
        Ok(())
    } else {
        Err(DockerPoolsError::Conflict {
            path: path.to_path_buf(),
        })
    }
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

/// The `daemon.json` a `dockerd` started with `args` reads: its
/// `--config-file`, resolved against its own working directory (`cwd`, read
/// only when needed) when relative, as dockerd does; else
/// [`DEFAULT_DAEMON_JSON`]. Temps' own working directory never counts.
pub fn daemon_config(
    args: &[String],
    cwd: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    match config_file_from_args(args) {
        None => Ok(PathBuf::from(DEFAULT_DAEMON_JSON)),
        Some(path) if path.is_absolute() => Ok(path),
        Some(path) => {
            let cwd = cwd().map_err(|reason| {
                format!(
                    "dockerd reads the relative --config-file {}, and its working directory \
                     cannot be read: {reason}",
                    path.display()
                )
            })?;
            Ok(cwd.join(path))
        }
    }
}

/// The Docker daemon systemd runs as `docker.service`: the one
/// `systemctl restart docker` restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemDaemon {
    pub pid: u32,
    /// Its argument list, `argv[0]` first.
    pub args: Vec<String>,
    /// Its executable (`/proc/<pid>/exe`), when readable.
    pub exe: Option<PathBuf>,
    /// The `daemon.json` it reads: its `--config-file` (relative to its
    /// working directory, as dockerd resolves it), else [`DEFAULT_DAEMON_JSON`].
    pub config: PathBuf,
}

impl SystemDaemon {
    /// Whether this daemon holds the listening Unix socket at `socket` right
    /// now: the socket's inode, from `/proc/net/unix`, is one of its open
    /// file descriptors. That covers `-H`, `hosts` in daemon.json and
    /// systemd socket activation (`fd://`) alike, and proves the live
    /// listener rather than a saved setting. Needs root to read the
    /// daemon's descriptors.
    pub fn listens_on(&self, socket: &Path) -> Result<bool, String> {
        let wanted = std::fs::canonicalize(socket)
            .map_err(|error| format!("cannot resolve the socket {}: {error}", socket.display()))?;
        let table = std::fs::read_to_string("/proc/net/unix")
            .map_err(|error| format!("cannot read /proc/net/unix: {error}"))?;
        let listeners = listening_inodes(&table, |path| {
            std::fs::canonicalize(path).is_ok_and(|path| path == wanted)
        });
        if listeners.is_empty() {
            return Ok(false);
        }
        let fds = std::fs::read_dir(format!("/proc/{}/fd", self.pid)).map_err(|error| {
            format!(
                "cannot read the open files of dockerd ({}): {error} (run as root)",
                self.pid
            )
        })?;
        let held = fds.flatten().filter_map(|fd| {
            std::fs::read_link(fd.path())
                .ok()
                .and_then(|link| socket_inode(&link.to_string_lossy()))
        });
        holds_the_listener(socket, &listeners, held)
    }
}

/// Whether a daemon holding the socket inodes `held` is the one listening
/// at `socket`, given the `listeners` `/proc/net/unix` records at that path.
/// More than one listener means a socket was unlinked and the path bound
/// again: the table cannot tell which one the path reaches now, so this
/// fails rather than guess, and nothing is changed or restarted.
pub fn holds_the_listener(
    socket: &Path,
    listeners: &[u64],
    held: impl IntoIterator<Item = u64>,
) -> Result<bool, String> {
    match listeners {
        [] => Ok(false),
        [listener] => Ok(held.into_iter().any(|inode| inode == *listener)),
        _ => Err(format!(
            "{} listening sockets are recorded at {} (one was unlinked and the path bound \
             again), so which daemon answers there cannot be told",
            listeners.len(),
            socket.display()
        )),
    }
}

/// The inodes of listening Unix sockets in a `/proc/net/unix` table whose
/// path `same` accepts.
pub fn listening_inodes(table: &str, same: impl Fn(&str) -> bool) -> Vec<u64> {
    /// `__SO_ACCEPTCON`: the socket is listening.
    const ACCEPTING: u32 = 0x0001_0000;
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let flags = u32::from_str_radix(fields.get(3)?, 16).ok()?;
            let inode: u64 = fields.get(6)?.parse().ok()?;
            let path = fields.get(7)?;
            (flags & ACCEPTING != 0 && same(path)).then_some(inode)
        })
        .collect()
}

/// The inode in a socket descriptor's link target, `socket:[12345]`.
pub fn socket_inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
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
    let args: Vec<String> = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    let config = daemon_config(&args, || {
        std::fs::read_link(proc_dir.join("cwd"))
            .map_err(|error| format!("dockerd ({pid}): {error}"))
    })?;
    Ok(SystemDaemon {
        pid,
        exe: std::fs::read_link(proc_dir.join("exe")).ok(),
        args,
        config,
    })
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

/// The arguments that ask dockerd to validate `config` exactly as the
/// running service would load it: its own flags (a key set both as a flag
/// and in the file is refused), with `config` as its configuration file.
pub fn validation_args(daemon_args: &[String], config: &Path) -> Vec<String> {
    let mut args = Vec::new();
    let mut rest = daemon_args.iter().skip(1);
    while let Some(arg) = rest.next() {
        if arg == "--config-file" {
            rest.next();
        } else if !arg.starts_with("--config-file=") && arg != "--validate" {
            args.push(arg.clone());
        }
    }
    args.push("--validate".to_string());
    args.push("--config-file".to_string());
    args.push(config.to_string_lossy().into_owned());
    args
}

/// Ask the service's own `dockerd`, with its own flags, whether it would
/// start with `config` as its configuration file.
async fn validate(daemon: &SystemDaemon, config: &Path) -> Validation {
    let program = daemon
        .exe
        .clone()
        .unwrap_or_else(|| PathBuf::from("dockerd"));
    let run = tokio::process::Command::new(program)
        .args(validation_args(&daemon.args, config))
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
    /// The IPv4 pools Docker was configured with; empty for the built-in
    /// ones (or an IPv6-only list, see `explicit`).
    pub configured: Vec<AddressPool>,
    /// Docker reports a `default-address-pools` list at all (IPv6 entries
    /// included): it is configured, whatever its IPv4 part.
    pub explicit: bool,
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
    let reported = info.default_address_pools.as_deref().unwrap_or_default();
    Ok(DockerPoolState {
        configured: parse_pools(reported),
        explicit: !reported.is_empty(),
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
    /// Rootless Docker, configured in its own `daemon.json`.
    pub rootless: bool,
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
        // An upper bound: Docker also skips ranges the host already routes.
        let room = format!(
            "room for up to {} more network{} of {} ({} in use)",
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
                 (`sudo systemctl restart docker`). {RESTART_EFFECT}",
                path.display()
            ),
            None if self.built_in && self.rootless => format!(
                "{why}. Fix: add `\"{POOLS_KEY}\": [{{ \"base\": \"{}\", \"size\": {} }}]` to \
                 rootless Docker's own ~/.config/docker/daemon.json, then `systemctl --user \
                 restart docker`",
                TEMPS_POOL_BASE, TEMPS_POOL_SIZE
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
pub fn assess(configured: &[AddressPool], subnets: &[Ipv4Net], rootless: bool) -> PoolAssessment {
    let built_in = configured.is_empty();
    let pools = if built_in {
        built_in_pools()
    } else {
        effective_pools(configured)
    };
    let capacity: u64 = pools.iter().map(AddressPool::capacity).sum();
    let used: u64 = pools.iter().map(|pool| used_blocks(pool, subnets)).sum();
    PoolAssessment {
        built_in,
        rootless,
        capacity,
        used,
        free: capacity.saturating_sub(used),
    }
}

/// The pools Docker's allocator keeps: a pool whose range lies inside
/// another listed pool adds no networks of its own, so it is dropped (the
/// wider one stays; of two identical ranges, the first).
pub fn effective_pools(pools: &[AddressPool]) -> Vec<AddressPool> {
    pools
        .iter()
        .enumerate()
        .filter(|(index, pool)| {
            !pools.iter().enumerate().any(|(other_index, other)| {
                other_index != *index
                    && other.base.contains(&pool.base)
                    && (other.base != pool.base || other_index < *index)
            })
        })
        .map(|(_, pool)| *pool)
        .collect()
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

/// Whether `daemon.json` at `path` sets a non-empty `default-address-pools`
/// (readable, valid JSON). An empty list keeps the built-in pools.
pub fn file_sets_pools(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .get(POOLS_KEY)?
                .as_array()
                .map(|pools| !pools.is_empty())
        })
        .unwrap_or(false)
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
            Ensured::AlreadyConfigured(pools) if pools.is_empty() => {
                format!("Docker already sets `{POOLS_KEY}` (IPv6 pools only); left as it is.")
            }
            Ensured::AlreadyConfigured(pools) => format!(
                "Docker already sets `{POOLS_KEY}` ({}); left as it is.",
                pools
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Ensured::PendingRestart { path, written } => format!(
                "{}. Docker applies it when it restarts. {RESTART_EFFECT} Run `sudo systemctl \
                 restart docker` when that is acceptable (or `sudo temps doctor docker-pools \
                 --fix --restart-docker`). {EXISTING}",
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
    if state.explicit {
        return Ok(Ensured::AlreadyConfigured(state.configured));
    }
    if state.rootless {
        return Ok(Ensured::Skipped(
            "rootless Docker reads its own daemon.json (~/.config/docker/daemon.json); add \
             `default-address-pools` there"
                .to_string(),
        ));
    }
    // Only the daemon systemd runs as docker.service, and only when it holds
    // the socket just inspected: that is the daemon whose configuration is
    // edited and the one `systemctl restart docker` restarts, so the
    // container count above is its own.
    let daemon = match system_daemon().await {
        Ok(daemon) => daemon,
        Err(reason) => return Ok(Ensured::Skipped(reason)),
    };
    let socket = Path::new(endpoint.host.trim_start_matches("unix://"));
    match daemon.listens_on(socket) {
        Ok(true) => {}
        Ok(false) => {
            return Ok(Ensured::Skipped(format!(
                "Docker at {} is not the daemon systemd runs as docker.service",
                endpoint.host
            )))
        }
        Err(reason) => return Ok(Ensured::Skipped(reason)),
    }
    let path = daemon.config.clone();
    // Checked by the service's own dockerd, with its flags, before it is put
    // in place, and so is a pool already written but not applied: Docker is
    // never restarted onto, nor left with, a file it would refuse.
    let staged = stage_pool(&path, async |file: &Path| validate(&daemon, file).await).await?;
    let (written, contents) = match staged {
        WriteOutcome::AlreadySet => (None, None),
        WriteOutcome::SetEmpty => {
            return Ok(Ensured::Skipped(format!(
                "{} sets an empty `{POOLS_KEY}`, which keeps Docker on its built-in pools",
                path.display()
            )))
        }
        WriteOutcome::Written { backup, contents } => (Some(backup), Some(contents)),
    };
    let mut choice = restart_choice(
        options.restart_requested,
        state.containers,
        options.restart_unasked_when_empty,
        options.interactive,
    );
    if choice == RestartChoice::NoContainers {
        // Counted again right before the restart, straight from Docker's
        // info: one may have been created since. (One created after this
        // is still stopped; only asking would rule that out.)
        let now = container_count(&docker).await;
        if now != Some(0) {
            choice = restart_choice(false, now, false, options.interactive);
        }
    }
    let restart = match choice {
        RestartChoice::Requested | RestartChoice::NoContainers => true,
        RestartChoice::Ask => confirm_restart(),
        RestartChoice::Leave => false,
    };
    if !restart {
        return Ok(Ensured::PendingRestart { path, written });
    }
    if let Err(reason) = restart_docker(true).await {
        let rolled_back = match (&written, &contents) {
            (Some(backup), Some(contents)) => match restore(&path, backup.as_deref(), contents) {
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
            _ => "daemon.json was not changed by this run; see `journalctl -u docker`.".to_string(),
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

/// Docker's count of containers (running or not), `None` when it does not
/// answer in time. One `GET /info`, nothing else: unlike [`inspect`], it does
/// not then list networks, so the count is as fresh as it can be when the
/// restart is decided.
pub async fn container_count(docker: &bollard::Docker) -> Option<i64> {
    tokio::time::timeout(API_TIMEOUT, docker.info())
        .await
        .ok()?
        .ok()?
        .containers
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

/// What restarting Docker does to the host's containers.
pub const RESTART_EFFECT: &str = "Restarting Docker stops every container on this host (unless \
     live-restore is on); those with a restart policy start again, those without one stay \
     stopped until someone starts them.";

/// The question asked before restarting Docker.
pub const RESTART_QUESTION: &str = "Restart Docker now so it uses the new address pool? It stops \
     every container on this host (unless live-restore is on); those without a restart policy \
     stay stopped until started again";
