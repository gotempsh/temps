// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How the Docker daemon must be told to mount a path this process can see.
//!
//! A bind mount's source is resolved by the daemon, on the daemon's
//! filesystem. A native process shares that filesystem, so a path it wrote is
//! a path the daemon can mount. A process in a container does not: asking the
//! daemon to bind `/app/data/secrets/web` names a directory on the *host*,
//! which the daemon silently creates empty, and the workload starts with none
//! of the files this process wrote.
//!
//! What such a process can hand to the daemon instead depends on how its own
//! container was given the directory:
//!
//! - bound from a host path: the same file is at that host path plus the
//!   remainder, which the daemon can bind;
//! - a named volume: the daemon can mount that volume, narrowed to the
//!   remainder with a volume subpath (Docker Engine 26.0, API 1.45);
//! - neither (the container's own writable layer): the daemon has no way to
//!   mount it, and saying so is the only honest answer.
//!
//! [`DaemonMounts`] finds out which applies, once, by inspecting this
//! process's own container, and [`DaemonMounts::resolve`] answers per path.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use bollard::models::{Mount, MountType, MountVolumeOptions};
use bollard::Docker;
use thiserror::Error;
use tokio::sync::OnceCell;

use crate::runtime::ExecutionEnvironment;

/// First Docker Engine API version that accepts a volume subpath.
const VOLUME_SUBPATH_API_VERSION: (u32, u32) = (1, 45);

/// Where the files of one mount of this process's own container come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnMountSource {
    /// Bound from this path on the daemon's host.
    HostPath(PathBuf),
    /// A named volume, mounted from its root.
    Volume(String),
    /// A directory of a named volume (`--mount ...,volume-subpath=`): this
    /// container sees `subpath` of `volume` at the mount's destination.
    VolumeDirectory { volume: String, subpath: String },
    /// A mount the daemon cannot give to another container (tmpfs, image,
    /// pipe). Kept so a path under it is refused, rather than translated
    /// through a mount further out that it hides.
    Unsupported { kind: String },
}

/// One mount of this process's own container, as the daemon reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnMount {
    /// Where it is mounted inside this container.
    pub destination: PathBuf,
    pub source: OwnMountSource,
    /// This container has it read-only. A workload must not get it writable.
    pub read_only: bool,
}

/// What the daemon can see of this process's filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonFilesystemView {
    /// The process runs natively: every path it sees, the daemon sees.
    Shared,
    /// The process runs in a container: only its mounts reach the daemon.
    Container {
        /// This process's own container, for error messages.
        container: String,
        mounts: Vec<OwnMount>,
        /// Whether the daemon accepts a volume subpath, and the API version
        /// it reported.
        volume_subpath_supported: bool,
        api_version: String,
    },
}

/// What to give the daemon so a workload sees a path of this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonMountSource {
    /// Bind this path on the daemon's host.
    HostPath(PathBuf),
    /// Mount this named volume, narrowed to `subpath` when it is set.
    VolumeSubpath {
        volume: String,
        subpath: Option<String>,
    },
}

impl DaemonMountSource {
    /// The mount that puts this source at `target` in a workload.
    pub fn into_mount(self, target: &str, read_only: bool) -> Mount {
        match self {
            Self::HostPath(path) => Mount {
                target: Some(target.to_string()),
                source: Some(path.to_string_lossy().into_owned()),
                typ: Some(MountType::BIND),
                read_only: Some(read_only),
                ..Default::default()
            },
            Self::VolumeSubpath { volume, subpath } => Mount {
                target: Some(target.to_string()),
                source: Some(volume),
                typ: Some(MountType::VOLUME),
                read_only: Some(read_only),
                volume_options: Some(MountVolumeOptions {
                    // The directory already holds what the workload must see;
                    // never seed it from the image.
                    no_copy: Some(true),
                    subpath,
                    ..Default::default()
                }),
                ..Default::default()
            },
        }
    }
}

#[derive(Debug, Error)]
pub enum DaemonMountError {
    #[error("Cannot mount '{path}' into a workload: the path is not absolute")]
    RelativePath { path: String },

    #[error(
        "Cannot mount '{path}' into a workload: the path (with its links resolved) is not valid \
         UTF-8, and the Docker API names mounts in UTF-8, so the daemon would be given a \
         different directory. Rename the directory, or point the path at one with a UTF-8 name"
    )]
    NotUtf8 { path: String },

    #[error(
        "Cannot mount '{path}' into a workload: the path contains '..', so the directory the \
         daemon would mount can differ from the one Temps prepared. Use a path without '..' \
         (check TEMPS_DATA_DIR)"
    )]
    ParentComponent { path: String },

    #[error(
        "Cannot mount '{path}' into a workload: it is on the {kind} mount at '{destination}' of \
         Temps' container '{container}', which the Docker daemon cannot give to another \
         container. Remove that mount, or make it a named volume or a host directory"
    )]
    UnsupportedMount {
        path: String,
        destination: String,
        kind: String,
        container: String,
    },

    #[error(
        "Cannot mount '{path}' into a workload: Temps runs in container '{container}' and that \
         path is in the container's own filesystem, which the Docker daemon cannot mount. Mount \
         a named volume or a host directory at a parent of '{path}' in the Temps container \
         (the data directory is the usual one) and restart Temps"
    )]
    NotOnAMount { path: String, container: String },

    #[error(
        "Cannot mount '{path}' into a workload: it is inside the named volume '{volume}', and \
         mounting a directory of a volume needs Docker Engine 26.0 (API 1.45) or newer; this \
         daemon reports API {api_version}. Upgrade Docker, or give the Temps container that \
         directory as a bind mount from a host path instead of a named volume"
    )]
    VolumeSubpathUnsupported {
        path: String,
        volume: String,
        api_version: String,
    },

    #[error(
        "Cannot tell which container Temps runs in, so paths cannot be translated for the Docker \
         daemon: {reason}"
    )]
    OwnContainerUnknown { reason: String },

    #[error("Failed to inspect Temps' own container '{container}': {reason}")]
    InspectFailed { container: String, reason: String },

    #[error(
        "Cannot mount '{path}' into a workload: resolving the links in it inside Temps' \
         container failed: {reason}"
    )]
    Unresolvable { path: String, reason: String },

    #[error(
        "Cannot mount '{path}' writable into a workload: it is on the mount at '{destination}', \
         which Temps' container '{container}' has read-only, and a workload must not get more \
         access to it than Temps has. Mount that directory read-write into the Temps container, \
         or use a directory that is"
    )]
    ReadOnlyMount {
        path: String,
        destination: String,
        container: String,
    },

    #[error(
        "Cannot mount '{path}' into a workload: Temps' container '{container}' has a separate \
         mount at '{nested}' inside it, which one mount of '{path}' cannot carry, so the workload \
         would see different files there than Temps does. Remove the mount at '{nested}', or use \
         a directory with no mount inside it"
    )]
    NestedMount {
        path: String,
        nested: String,
        container: String,
    },

    #[error("Failed to read the Docker daemon version: {reason}")]
    VersionFailed { reason: String },
}

impl DaemonFilesystemView {
    /// What to give the daemon so a workload sees `path`, read-only.
    pub fn resolve(&self, path: &Path) -> Result<DaemonMountSource, DaemonMountError> {
        self.resolve_with_access(path, false)
    }

    /// What to give the daemon so a workload sees `path` and may write to
    /// it: refused when this container itself has it read-only.
    pub fn resolve_writable(&self, path: &Path) -> Result<DaemonMountSource, DaemonMountError> {
        self.resolve_with_access(path, true)
    }

    fn resolve_with_access(
        &self,
        path: &Path,
        writable: bool,
    ) -> Result<DaemonMountSource, DaemonMountError> {
        if !path.is_absolute() {
            return Err(DaemonMountError::RelativePath {
                path: path.display().to_string(),
            });
        }
        // The daemon gets the path as a JSON string: a byte that is not UTF-8
        // would be replaced, naming another directory.
        if path.to_str().is_none() {
            return Err(DaemonMountError::NotUtf8 {
                path: path.display().to_string(),
            });
        }
        // `..` is resolved by the filesystem but not by prefix matching, so
        // the translated directory could differ from the one on disk.
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(DaemonMountError::ParentComponent {
                path: path.display().to_string(),
            });
        }
        let (container, mounts, volume_subpath_supported, api_version) = match self {
            Self::Shared => return Ok(DaemonMountSource::HostPath(path.to_path_buf())),
            Self::Container {
                container,
                mounts,
                volume_subpath_supported,
                api_version,
            } => (container, mounts, *volume_subpath_supported, api_version),
        };
        // The innermost mount containing the path is the one that backs it.
        let backing = mounts
            .iter()
            .filter_map(|mount| {
                path.strip_prefix(&mount.destination)
                    .ok()
                    .map(|remainder| (mount, remainder))
            })
            .max_by_key(|(mount, _)| mount.destination.components().count());
        let Some((mount, remainder)) = backing else {
            return Err(DaemonMountError::NotOnAMount {
                path: path.display().to_string(),
                container: container.clone(),
            });
        };
        // A mount of this container beneath the path shadows part of it here;
        // the daemon would give the workload what is underneath instead,
        // with the outer mount's access.
        if let Some(nested) = mounts
            .iter()
            .find(|other| other.destination != path && other.destination.starts_with(path))
        {
            return Err(DaemonMountError::NestedMount {
                path: path.display().to_string(),
                nested: nested.destination.display().to_string(),
                container: container.clone(),
            });
        }
        if writable && mount.read_only {
            return Err(DaemonMountError::ReadOnlyMount {
                path: path.display().to_string(),
                destination: mount.destination.display().to_string(),
                container: container.clone(),
            });
        }
        let (volume, subpath) = match &mount.source {
            OwnMountSource::HostPath(host_path) => {
                return Ok(DaemonMountSource::HostPath(host_path.join(remainder)));
            }
            OwnMountSource::Unsupported { kind } => {
                return Err(DaemonMountError::UnsupportedMount {
                    path: path.display().to_string(),
                    destination: mount.destination.display().to_string(),
                    kind: kind.clone(),
                    container: container.clone(),
                });
            }
            OwnMountSource::Volume(volume) => (volume, volume_subpath(remainder)),
            // This container sees only `own` of the volume: the workload's
            // directory is inside it.
            OwnMountSource::VolumeDirectory {
                volume,
                subpath: own,
            } => {
                let within = volume_subpath(remainder);
                let joined = match within {
                    Some(within) => format!("{}/{}", own.trim_matches('/'), within),
                    None => own.trim_matches('/').to_string(),
                };
                (volume, (!joined.is_empty()).then_some(joined))
            }
        };
        if subpath.is_some() && !volume_subpath_supported {
            return Err(DaemonMountError::VolumeSubpathUnsupported {
                path: path.display().to_string(),
                volume: volume.clone(),
                api_version: api_version.clone(),
            });
        }
        Ok(DaemonMountSource::VolumeSubpath {
            volume: volume.clone(),
            subpath,
        })
    }
}

/// `remainder` as a volume subpath: `/`-separated, `None` for the volume root.
fn volume_subpath(remainder: &Path) -> Option<String> {
    let parts: Vec<String> = remainder
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// The ID of the container whose mount namespace `mountinfo` describes.
///
/// Docker binds `/etc/hostname`, `/etc/hosts` and `/etc/resolv.conf` from
/// `<docker root>/containers/<id>/`, which makes the ID readable from inside
/// under both cgroup versions (cgroup v2 hides it from `/proc/self/cgroup`).
fn container_id_from_mountinfo(mountinfo: &str) -> Option<String> {
    // Only those three files identify the container: any other mount (a bind
    // of another container's log directory, say) can have a root under some
    // `/containers/<id>/` too. Each must be mounted at its `/etc` path from
    // the file of the same name, and all of them must agree.
    const IDENTITY_FILES: [&str; 3] = ["hostname", "hosts", "resolv.conf"];
    let mut found: Option<String> = None;
    for line in mountinfo.lines() {
        let mut fields = line.split_whitespace();
        // Field 4 is the root of the mount within its filesystem, field 5
        // where it is mounted.
        let (Some(root), Some(mount_point)) = (fields.nth(3), fields.next()) else {
            continue;
        };
        let Some(file) = mount_point.strip_prefix("/etc/") else {
            continue;
        };
        if !IDENTITY_FILES.contains(&file) {
            continue;
        }
        let Some((_, after)) = root.rsplit_once("/containers/") else {
            continue;
        };
        let Some((id, root_file)) = after.split_once('/') else {
            continue;
        };
        let is_container_id = id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !is_container_id || root_file != file {
            continue;
        }
        match &found {
            Some(previous) if previous != id => return None,
            _ => found = Some(id.to_string()),
        }
    }
    found
}

/// Whether `api_version` (`"1.45"`) accepts a volume subpath. An unreadable
/// version is treated as too old: the daemon would reject the mount anyway,
/// with a less useful message.
fn supports_volume_subpath(api_version: &str) -> bool {
    let mut parts = api_version.trim().split('.');
    let parsed = (
        parts.next().and_then(|part| part.parse::<u32>().ok()),
        parts.next().and_then(|part| part.parse::<u32>().ok()),
    );
    match parsed {
        (Some(major), Some(minor)) => (major, minor) >= VOLUME_SUBPATH_API_VERSION,
        _ => false,
    }
}

/// The mounts of an inspected container, as sources the daemon can mount
/// again or as boundaries it cannot.
///
/// `mounts` is the container's `Mounts`; `requested` its `HostConfig.Mounts`,
/// which alone records a volume mounted from a subdirectory; `tmpfs` its
/// `HostConfig.Tmpfs` targets, which `Mounts` does not list.
fn own_mounts(
    mounts: Vec<bollard::models::MountPoint>,
    requested: &[bollard::models::Mount],
    tmpfs: &[String],
) -> Vec<OwnMount> {
    let requested_subpath = |destination: &Path| -> Option<String> {
        requested
            .iter()
            .filter(|mount| mount.typ == Some(MountType::VOLUME))
            .find(|mount| mount.target.as_deref().map(Path::new) == Some(destination))
            .and_then(|mount| mount.volume_options.as_ref()?.subpath.clone())
            .map(|subpath| subpath.trim_matches('/').to_string())
            .filter(|subpath| !subpath.is_empty())
    };
    let mut own: Vec<OwnMount> = mounts
        .into_iter()
        .filter_map(|mount| {
            let destination = PathBuf::from(mount.destination?);
            let source = match mount.typ.as_deref() {
                Some("bind") => OwnMountSource::HostPath(PathBuf::from(mount.source?)),
                Some("volume") => {
                    let volume = mount.name?;
                    match requested_subpath(&destination) {
                        Some(subpath) => OwnMountSource::VolumeDirectory { volume, subpath },
                        None => OwnMountSource::Volume(volume),
                    }
                }
                // tmpfs, image and pipe mounts cannot be given to a workload,
                // but they still hide whatever lies under them.
                other => OwnMountSource::Unsupported {
                    kind: other.unwrap_or("unknown").to_string(),
                },
            };
            Some(OwnMount {
                destination,
                source,
                read_only: mount.rw == Some(false),
            })
        })
        .collect();
    for target in tmpfs {
        let destination = PathBuf::from(target);
        if !own.iter().any(|mount| mount.destination == destination) {
            own.push(OwnMount {
                destination,
                source: OwnMountSource::Unsupported {
                    kind: "tmpfs".to_string(),
                },
                read_only: false,
            });
        }
    }
    own
}

/// `path` with every link resolved in this process's filesystem.
///
/// The daemon resolves a bind source in its own filesystem, so a link the
/// path crosses (an absolute one above all) can lead it somewhere else than
/// the directory this process prepared. Resolving links here first means the
/// translated path names the real directory, or is refused when that is on
/// no mount the daemon can see. A part that does not exist yet holds no link
/// and is kept as it is; a link whose target does not exist here is refused,
/// since the daemon could find its target on the host.
fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(canonical) => {
                return Ok(missing
                    .iter()
                    .rev()
                    .fold(canonical, |joined, part| joined.join(part)));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // `canonicalize` answers NotFound for a link whose target is
                // missing too; that link is there, and must not be kept as a
                // name the daemon would follow on its own filesystem.
                if std::fs::symlink_metadata(existing).is_ok() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!(
                            "'{}' is a link whose target does not exist in this container",
                            existing.display()
                        ),
                    ));
                }
                let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                    return Err(error);
                };
                missing.push(name.to_owned());
                existing = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn discover_container_view(
    docker: &Docker,
) -> Result<DaemonFilesystemView, DaemonMountError> {
    // Only the mount table identifies this container: Docker bind-mounts its
    // own `hostname`, `hosts` and `resolv.conf` files from the container's
    // directory, which is named by its full ID. A hostname is not an
    // identity: an operator can set it to anything, including another
    // container's name or short ID, whose mounts would then be used.
    let mountinfo = tokio::fs::read_to_string("/proc/self/mountinfo")
        .await
        .map_err(|error| DaemonMountError::OwnContainerUnknown {
            reason: format!("/proc/self/mountinfo could not be read: {error}"),
        })?;
    container_view_from_mountinfo(docker, &mountinfo).await
}

/// [`discover_container_view`] for this process's mount table `mountinfo`.
async fn container_view_from_mountinfo(
    docker: &Docker,
    mountinfo: &str,
) -> Result<DaemonFilesystemView, DaemonMountError> {
    let Some(container) = container_id_from_mountinfo(mountinfo) else {
        return Err(DaemonMountError::OwnContainerUnknown {
            reason: "/proc/self/mountinfo shows no file Docker mounts from a container's \
                     directory (/containers/<id>/hostname, hosts or resolv.conf), so this is \
                     not a Docker container Temps can identify"
                .to_string(),
        });
    };
    let inspected = docker
        .inspect_container(
            &container,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .map_err(|error| DaemonMountError::InspectFailed {
            container: container.clone(),
            reason: error.to_string(),
        })?;
    let version = docker
        .version()
        .await
        .map_err(|error| DaemonMountError::VersionFailed {
            reason: error.to_string(),
        })?;
    let api_version = version.api_version.unwrap_or_default();
    Ok(DaemonFilesystemView::Container {
        container: inspected
            .name
            .map(|name| name.trim_start_matches('/').to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or(container),
        mounts: {
            let host_config = inspected.host_config.unwrap_or_default();
            let tmpfs: Vec<String> = host_config.tmpfs.unwrap_or_default().into_keys().collect();
            own_mounts(
                inspected.mounts.unwrap_or_default(),
                &host_config.mounts.unwrap_or_default(),
                &tmpfs,
            )
        },
        volume_subpath_supported: supports_volume_subpath(&api_version),
        api_version,
    })
}

/// Translates paths of this process for the Docker daemon it creates
/// workloads on.
///
/// Cheap to clone and to construct: the daemon is asked once, on the first
/// path a containerized process needs translated. A native process never
/// asks.
#[derive(Debug, Clone)]
pub struct DaemonMounts {
    execution_environment: ExecutionEnvironment,
    docker: Option<Arc<Docker>>,
    view: Arc<OnceCell<DaemonFilesystemView>>,
}

impl DaemonMounts {
    /// For a process running in `execution_environment` that creates
    /// workloads on `docker`.
    pub fn new(execution_environment: ExecutionEnvironment, docker: Arc<Docker>) -> Self {
        Self {
            execution_environment,
            docker: Some(docker),
            view: Arc::new(OnceCell::new()),
        }
    }

    /// For the environment this process was started in.
    pub fn for_process(docker: Arc<Docker>) -> Self {
        Self::new(
            crate::runtime::execution_environment_compatibility(),
            docker,
        )
    }

    /// With a known view, for a native process and for tests.
    pub fn with_view(view: DaemonFilesystemView) -> Self {
        Self {
            execution_environment: ExecutionEnvironment::Host,
            docker: None,
            view: Arc::new(OnceCell::new_with(Some(view))),
        }
    }

    /// A native process's translator: every path is its own answer.
    pub fn shared() -> Self {
        Self::with_view(DaemonFilesystemView::Shared)
    }

    /// Whether a path the daemon reports (a container's mount source) is
    /// also this process's path: true only for a native process, whose
    /// filesystem the daemon shares. A containerized process sees the
    /// daemon's host only through its own mounts, often at other paths.
    pub fn daemon_paths_are_local(&self) -> bool {
        match self.view.get() {
            Some(view) => matches!(view, DaemonFilesystemView::Shared),
            None => {
                self.execution_environment == ExecutionEnvironment::Host || self.docker.is_none()
            }
        }
    }

    async fn view(&self) -> Result<&DaemonFilesystemView, DaemonMountError> {
        self.view
            .get_or_try_init(|| async {
                match (self.execution_environment, &self.docker) {
                    (ExecutionEnvironment::Host, _) | (_, None) => Ok(DaemonFilesystemView::Shared),
                    (ExecutionEnvironment::Docker, Some(docker)) => {
                        discover_container_view(docker).await
                    }
                }
            })
            .await
    }

    /// What to give the daemon so a workload sees `path` of this process.
    ///
    /// In a container, links in `path` are resolved here first
    /// ([`canonical_path`]), since the daemon would follow them in its own
    /// filesystem.
    pub async fn resolve(&self, path: &Path) -> Result<DaemonMountSource, DaemonMountError> {
        self.resolve_with_access(path, false).await
    }

    /// [`Self::resolve`] for a workload that writes to `path`: refused when
    /// this container itself has it read-only.
    pub async fn resolve_writable(
        &self,
        path: &Path,
    ) -> Result<DaemonMountSource, DaemonMountError> {
        self.resolve_with_access(path, true).await
    }

    async fn resolve_with_access(
        &self,
        path: &Path,
        writable: bool,
    ) -> Result<DaemonMountSource, DaemonMountError> {
        let view = self.view().await?;
        let checked_lexically = !path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, Component::ParentDir));
        if matches!(view, DaemonFilesystemView::Shared) || checked_lexically {
            return view.resolve_with_access(path, writable);
        }
        let owned = path.to_path_buf();
        let canonical = tokio::task::spawn_blocking(move || canonical_path(&owned))
            .await
            .map_err(|error| DaemonMountError::Unresolvable {
                path: path.display().to_string(),
                reason: error.to_string(),
            })?
            .map_err(|error| DaemonMountError::Unresolvable {
                path: path.display().to_string(),
                reason: error.to_string(),
            })?;
        view.resolve_with_access(&canonical, writable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container_view(mounts: Vec<OwnMount>, api_version: &str) -> DaemonFilesystemView {
        DaemonFilesystemView::Container {
            container: "temps-app".to_string(),
            mounts,
            volume_subpath_supported: supports_volume_subpath(api_version),
            api_version: api_version.to_string(),
        }
    }

    fn volume(destination: &str, name: &str) -> OwnMount {
        OwnMount {
            destination: PathBuf::from(destination),
            source: OwnMountSource::Volume(name.to_string()),
            read_only: false,
        }
    }

    fn bind(destination: &str, host_path: &str) -> OwnMount {
        OwnMount {
            destination: PathBuf::from(destination),
            source: OwnMountSource::HostPath(PathBuf::from(host_path)),
            read_only: false,
        }
    }

    #[test]
    fn test_native_process_binds_the_path_it_sees() {
        let source = DaemonFilesystemView::Shared
            .resolve(Path::new("/var/lib/temps/secrets/web"))
            .unwrap();

        assert_eq!(
            source,
            DaemonMountSource::HostPath(PathBuf::from("/var/lib/temps/secrets/web"))
        );
    }

    /// A path that is not UTF-8 is refused: the daemon would receive a
    /// lossy name, which can be another directory.
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/app/data/ws-\xff"));
        for view in [
            DaemonFilesystemView::Shared,
            container_view(Vec::new(), "1.47"),
        ] {
            assert!(
                matches!(
                    view.resolve_with_access(path, true),
                    Err(DaemonMountError::NotUtf8 { .. })
                ),
                "{view:?}"
            );
        }
    }

    #[test]
    fn test_path_in_a_named_volume_becomes_a_volume_subpath() {
        let view = container_view(vec![volume("/app/data", "temps_data")], "1.51");

        let source = view.resolve(Path::new("/app/data/secrets/web-1")).unwrap();

        assert_eq!(
            source,
            DaemonMountSource::VolumeSubpath {
                volume: "temps_data".to_string(),
                subpath: Some("secrets/web-1".to_string()),
            }
        );
    }

    #[test]
    fn test_volume_root_needs_no_subpath_even_on_an_old_daemon() {
        let view = container_view(vec![volume("/app/data", "temps_data")], "1.41");

        let source = view.resolve(Path::new("/app/data")).unwrap();

        assert_eq!(
            source,
            DaemonMountSource::VolumeSubpath {
                volume: "temps_data".to_string(),
                subpath: None,
            }
        );
    }

    #[test]
    fn test_path_in_a_host_bind_is_translated_to_the_host_path() {
        let view = container_view(vec![bind("/app/data", "/srv/temps")], "1.41");

        let source = view.resolve(Path::new("/app/data/secrets/web-1")).unwrap();

        assert_eq!(
            source,
            DaemonMountSource::HostPath(PathBuf::from("/srv/temps/secrets/web-1"))
        );
    }

    #[test]
    fn test_innermost_mount_backs_the_path() {
        let view = container_view(
            vec![
                volume("/app/data", "temps_data"),
                bind("/app/data/sandboxes", "/mnt/fast/sandboxes"),
            ],
            "1.51",
        );

        let source = view
            .resolve(Path::new("/app/data/sandboxes/sbx-1"))
            .unwrap();

        assert_eq!(
            source,
            DaemonMountSource::HostPath(PathBuf::from("/mnt/fast/sandboxes/sbx-1"))
        );
    }

    #[test]
    fn test_sibling_directory_with_a_shared_prefix_is_not_on_the_mount() {
        let view = container_view(vec![volume("/app/data", "temps_data")], "1.51");

        let error = view.resolve(Path::new("/app/database/x")).unwrap_err();

        assert!(matches!(
            error,
            DaemonMountError::NotOnAMount { ref path, ref container }
                if path == "/app/database/x" && container == "temps-app"
        ));
    }

    #[test]
    fn test_path_in_the_container_layer_is_refused_with_the_fix() {
        let view = container_view(vec![volume("/app/data", "temps_data")], "1.51");

        let error = view.resolve(Path::new("/tmp/work/sbx-1")).unwrap_err();

        let message = error.to_string();
        assert!(message.contains("/tmp/work/sbx-1"), "{message}");
        assert!(message.contains("temps-app"), "{message}");
        assert!(
            message.contains("named volume or a host directory"),
            "{message}"
        );
    }

    #[test]
    fn test_volume_subpath_on_an_old_daemon_is_refused_with_the_fix() {
        let view = container_view(vec![volume("/app/data", "temps_data")], "1.44");

        let error = view
            .resolve(Path::new("/app/data/secrets/web-1"))
            .unwrap_err();

        assert!(matches!(
            error,
            DaemonMountError::VolumeSubpathUnsupported { ref volume, ref api_version, .. }
                if volume == "temps_data" && api_version == "1.44"
        ));
        assert!(error.to_string().contains("Docker Engine 26.0"));
    }

    #[test]
    fn test_relative_path_is_refused() {
        let error = DaemonFilesystemView::Shared
            .resolve(Path::new("secrets/web"))
            .unwrap_err();

        assert!(matches!(error, DaemonMountError::RelativePath { .. }));
    }

    #[test]
    fn test_volume_subpath_api_version_boundary() {
        assert!(!supports_volume_subpath("1.44"));
        assert!(supports_volume_subpath("1.45"));
        assert!(supports_volume_subpath("1.51"));
        assert!(supports_volume_subpath("2.0"));
        assert!(!supports_volume_subpath(""));
        assert!(!supports_volume_subpath("latest"));
    }

    #[test]
    fn test_container_id_is_read_from_the_mount_table() {
        let id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let mountinfo = format!(
            "1200 1100 0:55 / / rw,relatime - overlay overlay rw\n\
             1201 1200 0:60 / /proc rw - proc proc rw\n\
             1210 1200 8:1 /var/lib/docker/containers/{id}/resolv.conf /etc/resolv.conf rw - ext4 /dev/sda1 rw\n\
             1211 1200 8:1 /var/lib/docker/containers/{id}/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n"
        );

        assert_eq!(
            container_id_from_mountinfo(&mountinfo),
            Some(id.to_string())
        );
    }

    #[test]
    fn test_another_containers_directory_mounted_elsewhere_does_not_identify_this_one() {
        let other = "1111111111111111111111111111111111111111111111111111111111111111";
        let own = "2222222222222222222222222222222222222222222222222222222222222222";
        let mountinfo = format!(
            "1200 1199 8:1 /var/lib/docker/containers/{other} /logs ro - ext4 /dev/sda1 rw\n\
             1211 1200 8:1 /var/lib/docker/containers/{own}/resolv.conf /etc/resolv.conf rw - ext4 /dev/sda1 rw\n\
             1212 1200 8:1 /var/lib/docker/containers/{own}/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n"
        );

        assert_eq!(
            container_id_from_mountinfo(&mountinfo).as_deref(),
            Some(own)
        );
    }

    #[test]
    fn test_identity_files_naming_two_containers_identify_none() {
        let first = "1111111111111111111111111111111111111111111111111111111111111111";
        let second = "2222222222222222222222222222222222222222222222222222222222222222";
        let mountinfo = format!(
            "1211 1200 8:1 /var/lib/docker/containers/{first}/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n\
             1212 1200 8:1 /var/lib/docker/containers/{second}/hosts /etc/hosts rw - ext4 /dev/sda1 rw\n"
        );

        assert_eq!(container_id_from_mountinfo(&mountinfo), None);
    }

    #[test]
    fn test_mount_table_without_a_container_names_none() {
        let mountinfo = "25 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n\
                         26 25 8:1 /var/lib/containers/short/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n";

        assert_eq!(container_id_from_mountinfo(mountinfo), None);
    }

    fn tmpfs(destination: &str) -> OwnMount {
        OwnMount {
            destination: PathBuf::from(destination),
            source: OwnMountSource::Unsupported {
                kind: "tmpfs".to_string(),
            },
            read_only: false,
        }
    }

    #[test]
    fn test_own_mounts_keep_binds_volumes_and_unsupported_boundaries() {
        let mounts = own_mounts(
            vec![
                bollard::models::MountPoint {
                    typ: Some("volume".to_string()),
                    name: Some("temps_data".to_string()),
                    source: Some("/var/lib/docker/volumes/temps_data/_data".to_string()),
                    destination: Some("/app/data".to_string()),
                    ..Default::default()
                },
                bollard::models::MountPoint {
                    typ: Some("bind".to_string()),
                    source: Some("/var/run/docker.sock".to_string()),
                    destination: Some("/var/run/docker.sock".to_string()),
                    ..Default::default()
                },
                bollard::models::MountPoint {
                    typ: Some("tmpfs".to_string()),
                    destination: Some("/app/data/scratch".to_string()),
                    ..Default::default()
                },
            ],
            &[],
            &["/run/cache".to_string()],
        );

        assert_eq!(
            mounts,
            vec![
                volume("/app/data", "temps_data"),
                bind("/var/run/docker.sock", "/var/run/docker.sock"),
                tmpfs("/app/data/scratch"),
                tmpfs("/run/cache"),
            ]
        );
    }

    #[test]
    fn test_own_volume_mounted_from_a_subdirectory_keeps_it() {
        let mounts = own_mounts(
            vec![bollard::models::MountPoint {
                typ: Some("volume".to_string()),
                name: Some("shared".to_string()),
                destination: Some("/app/data".to_string()),
                ..Default::default()
            }],
            &[Mount {
                typ: Some(MountType::VOLUME),
                source: Some("shared".to_string()),
                target: Some("/app/data".to_string()),
                volume_options: Some(MountVolumeOptions {
                    subpath: Some("install-a/".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            &[],
        );

        assert_eq!(
            mounts,
            vec![OwnMount {
                destination: PathBuf::from("/app/data"),
                source: OwnMountSource::VolumeDirectory {
                    volume: "shared".to_string(),
                    subpath: "install-a".to_string(),
                },
                read_only: false,
            }]
        );
    }

    #[test]
    fn test_path_in_a_volume_directory_is_prefixed_with_that_directory() {
        let view = container_view(
            vec![OwnMount {
                destination: PathBuf::from("/app/data"),
                source: OwnMountSource::VolumeDirectory {
                    volume: "shared".to_string(),
                    subpath: "install-a".to_string(),
                },
                read_only: false,
            }],
            "1.47",
        );

        assert_eq!(
            view.resolve(Path::new("/app/data/sandbox-workspaces/run-1"))
                .unwrap(),
            DaemonMountSource::VolumeSubpath {
                volume: "shared".to_string(),
                subpath: Some("install-a/sandbox-workspaces/run-1".to_string()),
            }
        );
        // The mount point itself is the volume directory, not the root.
        assert_eq!(
            view.resolve(Path::new("/app/data")).unwrap(),
            DaemonMountSource::VolumeSubpath {
                volume: "shared".to_string(),
                subpath: Some("install-a".to_string()),
            }
        );
    }

    #[test]
    fn test_a_nested_tmpfs_hides_the_volume_and_is_refused() {
        let view = container_view(
            vec![
                volume("/app/data", "temps_data"),
                tmpfs("/app/data/sandbox-workspaces"),
            ],
            "1.47",
        );

        let error = view
            .resolve(Path::new("/app/data/sandbox-workspaces/run-1"))
            .unwrap_err();

        assert!(
            matches!(error, DaemonMountError::UnsupportedMount { .. }),
            "{error}"
        );
        let message = error.to_string();
        assert!(
            message.contains("/app/data/sandbox-workspaces"),
            "{message}"
        );
        assert!(message.contains("tmpfs"), "{message}");
        // Elsewhere on the volume still translates.
        assert!(view.resolve(Path::new("/app/data/other")).is_ok());
    }

    #[test]
    fn test_a_parent_component_is_refused_before_translation() {
        let view = container_view(vec![volume("/app/data", "temps_data")], "1.47");

        let error = view
            .resolve(Path::new("/app/data/old/../current/run-1"))
            .unwrap_err();

        assert!(
            matches!(error, DaemonMountError::ParentComponent { .. }),
            "{error}"
        );
        assert!(matches!(
            DaemonFilesystemView::Shared.resolve(Path::new("/a/../b")),
            Err(DaemonMountError::ParentComponent { .. })
        ));
    }

    #[test]
    fn test_volume_subpath_mount_never_copies_image_content() {
        let mount = DaemonMountSource::VolumeSubpath {
            volume: "temps_data".to_string(),
            subpath: Some("secrets/web-1".to_string()),
        }
        .into_mount("/run/secrets", true);

        assert_eq!(mount.typ, Some(MountType::VOLUME));
        assert_eq!(mount.source.as_deref(), Some("temps_data"));
        assert_eq!(mount.target.as_deref(), Some("/run/secrets"));
        assert_eq!(mount.read_only, Some(true));
        let options = mount.volume_options.expect("volume options");
        assert_eq!(options.subpath.as_deref(), Some("secrets/web-1"));
        assert_eq!(options.no_copy, Some(true));
    }

    #[test]
    fn test_host_path_mount_is_a_bind() {
        let mount = DaemonMountSource::HostPath(PathBuf::from("/srv/temps/secrets/web-1"))
            .into_mount("/run/secrets", true);

        assert_eq!(mount.typ, Some(MountType::BIND));
        assert_eq!(mount.source.as_deref(), Some("/srv/temps/secrets/web-1"));
        assert_eq!(mount.read_only, Some(true));
        assert!(mount.volume_options.is_none());
    }

    /// A Temps data directory bound from `/srv/temps`, in a scratch tree.
    fn bound_data_dir() -> (tempfile::TempDir, PathBuf, DaemonMounts) {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let data = canonical_root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mounts = DaemonMounts::with_view(container_view(
            vec![bind(data.to_str().unwrap(), "/srv/temps")],
            "1.47",
        ));
        (root, data, mounts)
    }

    #[tokio::test]
    async fn test_a_link_out_of_the_mount_is_refused_not_followed_by_the_daemon() {
        let (root, data, mounts) = bound_data_dir();
        let outside = std::fs::canonicalize(root.path()).unwrap().join("work");
        std::fs::create_dir_all(outside.join("run-1")).unwrap();
        std::os::unix::fs::symlink(&outside, data.join("sandbox-workspaces")).unwrap();

        let error = mounts
            .resolve(&data.join("sandbox-workspaces/run-1"))
            .await
            .unwrap_err();

        assert!(
            matches!(error, DaemonMountError::NotOnAMount { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_a_link_within_the_mount_translates_to_its_target() {
        let (_root, data, mounts) = bound_data_dir();
        std::fs::create_dir_all(data.join("real/run-1")).unwrap();
        std::os::unix::fs::symlink(data.join("real"), data.join("sandbox-workspaces")).unwrap();

        let source = mounts
            .resolve(&data.join("sandbox-workspaces/run-1"))
            .await
            .unwrap();

        assert_eq!(
            source,
            DaemonMountSource::HostPath(PathBuf::from("/srv/temps/real/run-1"))
        );
    }

    #[tokio::test]
    async fn test_a_dangling_link_is_refused_not_passed_to_the_daemon() {
        let (_root, data, mounts) = bound_data_dir();
        // The target exists nowhere here; the daemon could find it on the host.
        std::os::unix::fs::symlink(
            "/nonexistent-workspace-target",
            data.join("sandbox-workspaces"),
        )
        .unwrap();

        for path in [
            data.join("sandbox-workspaces"),
            data.join("sandbox-workspaces/run-1"),
        ] {
            let error = mounts.resolve(&path).await.unwrap_err();
            assert!(
                matches!(error, DaemonMountError::Unresolvable { .. }),
                "{}: {error}",
                path.display()
            );
            assert!(error.to_string().contains("link"), "{error}");
        }
    }

    #[tokio::test]
    async fn test_a_path_not_created_yet_keeps_its_missing_part() {
        let (_root, data, mounts) = bound_data_dir();

        let source = mounts.resolve(&data.join("new/child")).await.unwrap();

        assert_eq!(
            source,
            DaemonMountSource::HostPath(PathBuf::from("/srv/temps/new/child"))
        );
    }

    /// Nothing listens on port 1: reaching Docker fails with `InspectFailed`.
    fn unreachable_daemon() -> Docker {
        Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION).unwrap()
    }

    #[tokio::test]
    async fn test_an_unidentified_mount_table_is_refused_before_asking_docker() {
        // A hostname file mounted from somewhere that is not a Docker
        // container directory: whatever the hostname says, it is not used.
        let mountinfo = "1211 1200 8:1 /var/lib/other-runtime/4f3c2b1a0e9d/hostname \
                         /etc/hostname rw - ext4 /dev/sda1 rw\n";

        let error = container_view_from_mountinfo(&unreachable_daemon(), mountinfo)
            .await
            .unwrap_err();

        assert!(
            matches!(error, DaemonMountError::OwnContainerUnknown { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_an_identified_mount_table_asks_docker_for_that_container() {
        let id = "4f3c2b1a0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e1d0c9b8a7f6e5d4c3b";
        let mountinfo = format!(
            "1211 1200 8:1 /var/lib/docker/containers/{id}/hostname /etc/hostname rw - ext4 \
             /dev/sda1 rw\n"
        );

        let error = container_view_from_mountinfo(&unreachable_daemon(), &mountinfo)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, DaemonMountError::InspectFailed { container, .. } if container == id),
            "{error}"
        );
    }

    /// A workspace with a separate mount inside it (a read-only config
    /// directory) cannot be given to a workload as one mount: refused, for
    /// reading and writing alike, instead of handing over what is under it.
    #[test]
    fn test_a_path_with_a_mount_inside_it_is_refused() {
        let view = container_view(
            vec![
                bind("/app/workspace", "/srv/temps/workspace"),
                OwnMount {
                    read_only: true,
                    ..bind("/app/workspace/config", "/srv/temps/config")
                },
            ],
            "1.47",
        );

        for error in [
            view.resolve(Path::new("/app/workspace")).unwrap_err(),
            view.resolve_writable(Path::new("/app/workspace"))
                .unwrap_err(),
        ] {
            assert!(
                matches!(&error, DaemonMountError::NestedMount { nested, .. }
                    if nested == "/app/workspace/config"),
                "{error}"
            );
        }
        // The nested mount itself, and a sibling directory, still resolve.
        assert_eq!(
            view.resolve(Path::new("/app/workspace/config")).unwrap(),
            DaemonMountSource::HostPath(PathBuf::from("/srv/temps/config"))
        );
        assert_eq!(
            view.resolve_writable(Path::new("/app/workspace/src"))
                .unwrap(),
            DaemonMountSource::HostPath(PathBuf::from("/srv/temps/workspace/src"))
        );
    }

    #[test]
    fn test_a_read_only_mount_is_refused_for_writing_but_not_for_reading() {
        let view = container_view(
            vec![OwnMount {
                read_only: true,
                ..bind("/app/config", "/srv/temps/config")
            }],
            "1.47",
        );
        let path = Path::new("/app/config/workspace");

        let error = view.resolve_writable(path).unwrap_err();
        assert!(
            matches!(error, DaemonMountError::ReadOnlyMount { .. }),
            "{error}"
        );
        assert_eq!(
            view.resolve(path).unwrap(),
            DaemonMountSource::HostPath(PathBuf::from("/srv/temps/config/workspace"))
        );
    }

    #[test]
    fn test_a_read_only_mount_is_recorded_from_inspect() {
        let mounts = own_mounts(
            vec![bollard::models::MountPoint {
                typ: Some("bind".to_string()),
                source: Some("/srv/temps/config".to_string()),
                destination: Some("/app/config".to_string()),
                rw: Some(false),
                ..Default::default()
            }],
            &[],
            &[],
        );

        assert!(mounts[0].read_only);
    }

    #[tokio::test]
    async fn test_native_translator_never_needs_a_daemon() {
        let source = DaemonMounts::shared()
            .resolve(Path::new("/var/lib/temps/secrets/web"))
            .await
            .unwrap();

        assert_eq!(
            source,
            DaemonMountSource::HostPath(PathBuf::from("/var/lib/temps/secrets/web"))
        );
    }
}
