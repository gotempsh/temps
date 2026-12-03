// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Volumes of a running stack that an earlier version mounted from a checkout.
//!
//! Such a stack keeps working until its checkout is removed: at that point its
//! files are gone, and Docker recreates the missing directory empty when the
//! container restarts. What is on disk (a worker keeps the checkout of the
//! running generation, and a restarted container writes to the recreated
//! directory) may be the only copy of the application's data.
//!
//! Temps never copies, sorts, moves or deletes any of it. A deployment that
//! would start without it is refused while the running stack still runs, with
//! the exact commands that copy it, for the operator to run.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use bollard::models::MountPoint;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::super::{ComposeError, ComposeExecutor, COMPOSE_PROJECT_LABEL};
use super::nofollow::{Dir, Entry, Kind};
use super::storage::Volumes;

/// How long listing containers may take before it is treated as failed.
pub(super) const CONTAINER_LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a container of the previous stack gets to stop, as `docker compose
/// down` does.
const STOP_TIMEOUT_SECONDS: i32 = 30;

/// How much is said about volumes before only their number is. The rest is
/// said once these are copied.
const MAX_DESCRIBED: usize = 64 * 1024;

/// A mount of the running stack whose source is in a checkout.
#[derive(Debug, Clone)]
pub(super) struct PreviousMount {
    container: String,
    /// Whether the container is running, or will be again.
    running: bool,
    service: String,
    target: String,
    /// The source as written in the Compose file it came from, when the
    /// container says where that was.
    relative: Option<String>,
    writable: bool,
    path: PathBuf,
}

/// One volume of a deployment, as far as the running stack may have it.
pub(super) struct NewVolume<'a> {
    pub written: &'a str,
    /// The normalized path in the checkout.
    pub key: &'a str,
    /// Where it is mounted, as `(service, container path)`.
    pub services: Vec<(&'a str, &'a str)>,
    pub storage: &'a str,
}

/// A place the running stack can still write to, instead of the storage the
/// volume gets. Kept in the plan and looked at again until the stack is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OldPlace {
    /// The volume, as written in the Compose file.
    written: String,
    /// Its name under the project's `binds` directory.
    storage: String,
    path: PathBuf,
    /// The containers that mount it, by name.
    containers: BTreeSet<String>,
}

/// What is found at a path in a checkout, without following a link.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    Gone,
    EmptyDirectory,
    Directory,
    File,
    /// Why the way there cannot be trusted or the thing is not understood.
    Unusual(String),
    Unreadable(String),
}

/// What became of the running stack by the time a deployment was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StackState {
    /// It was never touched.
    Running,
    /// It was stopped to look again, and started again.
    StartedAgain,
    /// It is stopped, for the reason given.
    Stopped(String),
}

impl PreviousMount {
    /// Whether this is the volume now mounted from `volume`. The same source
    /// is the same volume wherever it is mounted, and so is whatever a service
    /// finds at the same place.
    fn is(&self, volume: &NewVolume<'_>) -> bool {
        self.relative.as_deref() == Some(volume.key)
            || volume
                .services
                .contains(&(self.service.as_str(), self.target.as_str()))
    }
}

/// How many leading components of a host path name a directory Temps checks
/// source out into. Containers can mount what is below it, never the directory
/// itself.
///
/// The names are recognised wherever they are: checkouts have been under more
/// than one root, and a root that moved since (another data directory or
/// temporary directory) must not make a running stack's data look like
/// something else. `compose-stacks` is a name others use too, so what a worker
/// has always had below it counts as well. A directory that only happens to
/// look the same costs a refusal that says what to do, and only when a volume
/// of the deployment takes its place.
fn checkouts_dir_len(path: &Path) -> Option<usize> {
    let components: Vec<_> = path.components().collect();
    components
        .iter()
        .enumerate()
        .position(|(position, component)| {
            let Component::Normal(name) = component else {
                return false;
            };
            // <project>/<generation>/source
            let source = || {
                components
                    .get(position + 3)
                    .is_some_and(|component| component.as_os_str() == "source")
            };
            *name == "temps-deployments"
                || *name == "deployment-scratch"
                || (*name == "compose-stacks" && source())
                || name
                    .to_str()
                    .is_some_and(|name| name.starts_with("uploaded-source-"))
        })
        .map(|position| position + 1)
}

/// Whether a host path lies in a directory Temps checks source out to.
pub(super) fn is_checkout_path(path: &Path) -> bool {
    checkouts_dir_len(path).is_some()
}

/// A mount source as this process sees it: Docker Desktop reports host paths
/// under the mount point they have in its virtual machine.
pub(super) fn host_path(source: &str) -> PathBuf {
    match Path::new(source).strip_prefix("/host_mnt") {
        Ok(path) => Path::new("/").join(path),
        Err(_) => PathBuf::from(source),
    }
}

/// The directory or file on this host behind a mount: of a named volume, the
/// device it was created with.
pub(super) fn host_source(
    mount: &MountPoint,
    devices: &HashMap<String, PathBuf>,
) -> Option<PathBuf> {
    match mount.typ.as_deref() {
        Some("volume") => mount
            .name
            .as_ref()
            .and_then(|name| devices.get(name))
            .cloned(),
        _ => mount.source.as_deref().map(host_path),
    }
}

/// Open the directory `path` is in. A container may have mounted anything
/// below the directory checkouts are in and left links there, so from that
/// point on none is followed.
fn open_parent(path: &Path) -> io::Result<(Dir, &OsStr)> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other("it has no parent directory"));
    };
    // Of the whole path: `parent` may end above what makes it one.
    let trusted = checkouts_dir_len(path)
        .ok_or_else(|| io::Error::other("it is not in a deployment checkout"))?;
    let trusted_path: PathBuf = parent.components().take(trusted).collect();
    let mut dir = Dir::open(&trusted_path)?;
    for component in parent.components().skip(trusted) {
        let Component::Normal(component) = component else {
            return Err(io::Error::other("its path is not normalized"));
        };
        dir = dir.open_dir(component)?;
    }
    Ok((dir, name))
}

fn find(path: &Path) -> Found {
    let entry = || -> io::Result<Option<(Dir, &OsStr, Entry)>> {
        let (parent, name) = open_parent(path)?;
        Ok(parent.entry(name)?.map(|entry| (parent, name, entry)))
    };
    let found = match entry() {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) if is_link_error(&error) => {
            return Found::Unusual("a directory on the way to it is a symbolic link".to_string())
        }
        Err(error) => return Found::Unreadable(error.to_string()),
    };
    let Some((parent, name, entry)) = found else {
        return Found::Gone;
    };
    match entry.kind {
        Kind::File => Found::File,
        Kind::Directory => match parent.open_dir(name).and_then(|dir| dir.is_empty()) {
            Ok(true) => Found::EmptyDirectory,
            Ok(false) => Found::Directory,
            Err(error) => Found::Unreadable(error.to_string()),
        },
        Kind::Link => Found::Unusual("it is a symbolic link".to_string()),
        Kind::Other => Found::Unusual("it is neither a file nor a directory".to_string()),
    }
}

/// How opening a link with `O_NOFOLLOW` fails: as a link, or, where it must be
/// a directory, as not being one.
fn is_link_error(error: &io::Error) -> bool {
    [nix::libc::ELOOP, nix::libc::ENOTDIR]
        .iter()
        .any(|code| error.raw_os_error() == Some(*code))
}

/// Quote for a POSIX shell.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// A name that does not exist yet, so a copy that was interrupted is never
/// continued and never taken for a complete one.
fn fresh(path: &Path, purpose: &str) -> PathBuf {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{purpose}-{}", &id[..8]));
    PathBuf::from(name)
}

/// The command that copies `from` to the storage at `to`. It appears there
/// only once it is complete.
fn copy_command(from: &Path, to: &Path) -> String {
    let copy = fresh(to, "copy");
    // An empty directory Temps or Docker made; never one with anything in it.
    let make_room = if to.is_dir() {
        format!("rmdir -- {} && ", quoted(to))
    } else {
        String::new()
    };
    format!(
        "cp -a -- {} {} && {make_room}mv -- {} {}",
        quoted(from),
        quoted(&copy),
        quoted(&copy),
        quoted(to)
    )
}

fn overlap(one: &Path, other: &Path) -> bool {
    one.starts_with(other) || other.starts_with(one)
}

fn names(containers: &BTreeSet<String>) -> String {
    containers
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

impl OldPlace {
    /// Whether files are found where the running stack can write, and not in
    /// the storage it gets.
    fn conflict(&self, volumes: &Volumes) -> Result<Option<Found>, ComposeError> {
        Ok(match find(&self.path) {
            Found::Gone | Found::EmptyDirectory => None,
            found if volumes.is_empty(&self.storage)? => Some(found),
            _ => None,
        })
    }

    fn describe(&self, found: &Found, volumes: &Volumes) -> String {
        let storage = volumes.path(&self.storage);
        let mut text = format!("Volume '{}' is in {}. ", self.written, self.path.display());
        match found {
            Found::Unusual(reason) => text.push_str(&format!(
                "Temps does not follow it, because {reason}. Look at what is there, and put the \
                 files the application needs in {}",
                storage.display()
            )),
            Found::Unreadable(reason) => text.push_str(&format!(
                "Temps cannot read it ({reason}). Check that nothing on that path is a symbolic \
                 link, then copy it:\n\n  {}",
                copy_command(&self.path, &storage)
            )),
            Found::Directory | Found::File | Found::Gone | Found::EmptyDirectory => {
                text.push_str(&format!(
                    "Copy it:\n\n  {}",
                    copy_command(&self.path, &storage)
                ));
            }
        }
        text.push_str(&format!(
            "\n\nIf nothing in it is needed, move it away instead, and the volume starts from the \
             repository:\n\n  {}",
            self.move_away_command()
        ));
        text
    }

    fn move_away_command(&self) -> String {
        format!(
            "mv -- {} {}",
            quoted(&self.path),
            quoted(&fresh(&self.path, "unused"))
        )
    }
}

/// Several places for one volume: a second copy would not become part of the
/// first, so which one it is has to be said first.
fn describe_several(places: &[&OldPlace], volumes: &Volumes) -> String {
    let mut text = String::new();
    for place in places {
        if text.is_empty() {
            text = format!(
                "Volume '{}' is in {} places, and Temps does not combine them. Copy what the \
                 application needs from them into one of them, and move the others away. The next \
                 refusal then has the command that copies the one that is left to {}:\n",
                place.written,
                places.len(),
                volumes.path(&place.storage).display()
            );
        }
        text.push_str(&format!("\n  {}", place.move_away_command()));
    }
    text
}

/// Refuse when any place holds files a deployment would start without.
pub(super) fn refuse_old_places(
    project_name: &str,
    places: &[OldPlace],
    volumes: &Volumes,
    stack: &StackState,
) -> Result<(), ComposeError> {
    let mut conflicts: BTreeMap<&str, Vec<(&OldPlace, Found)>> = BTreeMap::new();
    for place in places {
        if let Some(found) = place.conflict(volumes)? {
            conflicts
                .entry(&place.storage)
                .or_default()
                .push((place, found));
        }
    }
    if conflicts.is_empty() {
        return Ok(());
    }
    let mut described = String::new();
    let mut containers = BTreeSet::new();
    let mut left_out = 0;
    for found in conflicts.values() {
        containers.extend(found.iter().flat_map(|(place, _)| place.containers.clone()));
        if described.len() > MAX_DESCRIBED {
            left_out += 1;
            continue;
        }
        if !described.is_empty() {
            described.push_str("\n\n");
        }
        match found.as_slice() {
            [(place, found)] => described.push_str(&place.describe(found, volumes)),
            several => {
                let places: Vec<_> = several.iter().map(|(place, _)| *place).collect();
                described.push_str(&describe_several(&places, volumes));
            }
        }
    }
    if left_out > 0 {
        described.push_str(&format!(
            "\n\nThis is also needed for {left_out} more volumes, which the next refusal names"
        ));
    }
    let state = match stack {
        StackState::Running => "The running stack was left as it is".to_string(),
        StackState::StartedAgain => {
            "It wrote them after this deployment was prepared. The stack was stopped to look again, \
             and then started again as it was"
                .to_string()
        }
        StackState::Stopped(reason) => format!("The stack is stopped: {reason}"),
    };
    Err(ComposeError::VolumesInCheckout {
        project: project_name.to_string(),
        details: format!(
            "the running stack stores files in the checkout of an earlier deployment, and the new \
             one would start without them. Temps does not copy or delete them. {state}. To go on, \
             on the machine that runs the stack and as root, first stop the containers that write \
             there, because a copy of files that are being written, above all of a database, can be \
             unusable:\n\n  docker stop {}\n\n{}\n\nThen deploy again without starting those \
             containers in between. Temps keeps what is copied as it is and does not put repository \
             content into it; the originals stay where they are",
            names(&containers),
            described
        ),
    })
}

impl ComposeExecutor {
    /// The host directories of the named volumes among `mounts` that were
    /// created with one. Docker reports its own directory as their source.
    pub(super) async fn volume_devices(
        &self,
        mounts: &[MountPoint],
    ) -> Result<HashMap<String, PathBuf>, ComposeError> {
        if !mounts
            .iter()
            .any(|mount| mount.typ.as_deref() == Some("volume"))
        {
            return Ok(HashMap::new());
        }
        let docker = self.require_docker()?;
        let options = None::<bollard::query_parameters::ListVolumesOptions>;
        let listed = tokio::time::timeout(CONTAINER_LIST_TIMEOUT, docker.list_volumes(options))
            .await
            .map_err(|_| {
                ComposeError::Docker(format!(
                    "listing volumes took longer than {}s",
                    CONTAINER_LIST_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|error| ComposeError::Docker(format!("list_volumes: {error}")))?;
        Ok(listed
            .volumes
            .unwrap_or_default()
            .into_iter()
            .filter_map(|volume| {
                let device = volume.options.get("device")?;
                Path::new(device)
                    .is_absolute()
                    .then(|| (volume.name.clone(), host_path(device)))
            })
            .collect())
    }

    /// Mounts from a checkout in the project's current containers.
    pub(super) async fn previous_checkout_mounts(
        &self,
        project_name: &str,
    ) -> Result<Vec<PreviousMount>, ComposeError> {
        let Ok(docker) = self.require_docker() else {
            return Ok(Vec::new());
        };
        let filters = HashMap::from([(
            "label".to_string(),
            vec![format!("{COMPOSE_PROJECT_LABEL}={project_name}")],
        )]);
        let options = bollard::query_parameters::ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let mut containers = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.list_containers(Some(options)),
        )
        .await
        .map_err(|_| {
            ComposeError::Docker(format!(
                "listing the containers of '{project_name}' took longer than {}s",
                CONTAINER_LIST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| {
            ComposeError::Docker(format!("list_containers for '{project_name}': {error}"))
        })?;
        // In the order Compose created them, which is that of their
        // dependencies.
        containers.sort_by_key(|container| container.created);
        let all: Vec<MountPoint> = containers
            .iter()
            .flat_map(|container| container.mounts.iter().flatten().cloned())
            .collect();
        let devices = self.volume_devices(&all).await?;
        let mut mounts = Vec::new();
        for container in containers {
            let label = |name: &str| {
                container
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(name))
                    .cloned()
            };
            let name = container
                .names
                .as_ref()
                .and_then(|names| names.first())
                .map(|name| name.trim_start_matches('/').to_string())
                .or_else(|| container.id.clone());
            let Some(name) = name else {
                continue;
            };
            use bollard::models::ContainerSummaryStateEnum as State;
            let running = !matches!(
                container.state,
                Some(State::EXITED | State::CREATED | State::DEAD | State::REMOVING)
            );
            let service = label("com.docker.compose.service").unwrap_or_else(|| name.clone());
            let working_dir =
                label("com.docker.compose.project.working_dir").map(|dir| host_path(&dir));
            for mount in container.mounts.unwrap_or_default() {
                let (Some(path), Some(target)) =
                    (host_source(&mount, &devices), mount.destination.as_deref())
                else {
                    continue;
                };
                if is_checkout_path(&path) {
                    let relative = working_dir
                        .as_ref()
                        .and_then(|dir| path.strip_prefix(dir).ok())
                        .map(|relative| {
                            ComposeExecutor::lexically_normalize(&relative.to_string_lossy())
                        });
                    mounts.push(PreviousMount {
                        container: name.clone(),
                        running,
                        service: service.clone(),
                        target: super::normalize_target(target),
                        relative,
                        // Unknown counts as writable.
                        writable: mount.rw != Some(false),
                        path,
                    });
                }
            }
        }
        Ok(mounts)
    }

    /// Where the running stack can write, for every volume of a deployment
    /// whose storage has nothing in it. Returns those places, and what to tell
    /// the operator about the others.
    pub(super) async fn old_places(
        &self,
        project_name: &str,
        new: &[NewVolume<'_>],
        volumes: &Volumes,
    ) -> Result<(Vec<OldPlace>, Vec<String>), ComposeError> {
        let mounts = self.previous_checkout_mounts(project_name).await?;
        let mut places: BTreeMap<(String, PathBuf), OldPlace> = BTreeMap::new();
        let mut warnings = BTreeSet::new();
        for mount in &mounts {
            let found = find(&mount.path);
            let taken_by: Vec<_> = new.iter().filter(|volume| mount.is(volume)).collect();
            if found == Found::Gone {
                warnings.insert(format!(
                    "service '{}' of the running stack mounts '{}' from the checkout of an earlier \
                     deployment ({}), where there is nothing any more: files lost with it are not \
                     restored. This deployment stores the volume outside the checkout",
                    mount.service,
                    mount.target,
                    mount.path.display()
                ));
            }
            if !mount.writable {
                continue;
            }
            let mut needed = false;
            for volume in &taken_by {
                if volumes.is_empty(volume.storage)? {
                    needed = true;
                    places
                        .entry((volume.storage.to_string(), mount.path.clone()))
                        .or_insert_with(|| OldPlace {
                            written: volume.written.to_string(),
                            storage: volume.storage.to_string(),
                            path: mount.path.clone(),
                            containers: BTreeSet::new(),
                        })
                        .containers
                        .insert(mount.container.clone());
                }
            }
            if !needed && !matches!(found, Found::Gone | Found::EmptyDirectory) {
                warnings.insert(format!(
                    "the files service '{}' of the running stack stores at '{}' ({}) are not used \
                     by this deployment{}, and are left where they are",
                    mount.service,
                    mount.target,
                    mount.path.display(),
                    taken_by.first().map_or_else(String::new, |volume| format!(
                        ", which uses {}",
                        volumes.path(volume.storage).display()
                    ))
                ));
            }
        }
        // Whoever mounts what is above or below it writes there, too.
        for place in places.values_mut() {
            place.containers.extend(
                mounts
                    .iter()
                    .filter(|mount| mount.writable && overlap(&mount.path, &place.path))
                    .map(|mount| mount.container.clone()),
            );
        }
        Ok((
            places.into_values().collect(),
            warnings.into_iter().collect(),
        ))
    }

    /// Stop the containers that can write to the places a deployment was
    /// prepared without, and look at them once more. When files appeared in the
    /// meantime the containers are started again and the deployment is refused.
    pub(super) async fn stop_and_look_again(
        &self,
        project_name: &str,
        places: &[OldPlace],
        volumes: &Volumes,
    ) -> Result<(), ComposeError> {
        if places.is_empty() {
            return Ok(());
        }
        let docker = self.require_docker()?;
        let mut writers: Vec<String> = Vec::new();
        for mount in self.previous_checkout_mounts(project_name).await? {
            let writes = mount.running
                && mount.writable
                && places.iter().any(|place| overlap(&place.path, &mount.path));
            if writes && !writers.contains(&mount.container) {
                writers.push(mount.container);
            }
        }
        let mut outcome = Ok(());
        for container in &writers {
            let options = bollard::query_parameters::StopContainerOptions {
                t: Some(STOP_TIMEOUT_SECONDS),
                signal: None,
            };
            if let Err(error) = docker.stop_container(container, Some(options)).await {
                outcome = Err(ComposeError::Docker(format!(
                    "stop_container '{container}' of '{project_name}': {error}"
                )));
                break;
            }
        }
        if outcome.is_ok() {
            outcome = refuse_old_places(project_name, places, volumes, &StackState::StartedAgain);
        }
        let Err(error) = outcome else {
            return Ok(());
        };
        let mut failures = Vec::new();
        for container in &writers {
            if let Err(error) = docker.start_container(container, None).await {
                failures.push(format!("starting '{container}' again failed: {error}"));
            }
        }
        if failures.is_empty() || !matches!(error, ComposeError::VolumesInCheckout { .. }) {
            if !failures.is_empty() {
                warn!(project = %project_name, ?failures, "Could not start a stopped stack again");
            }
            return Err(error);
        }
        refuse_old_places(
            project_name,
            places,
            volumes,
            &StackState::Stopped(failures.join("; ")),
        )?;
        Err(error)
    }

    /// Docker never changes the device of a named volume that exists, and
    /// Compose keeps using the volume. Refuse while the previous stack runs
    /// rather than start one whose volume is in a removed checkout. Temps does
    /// not remove the volume itself: whether its files were saved is for the
    /// operator to say.
    pub(super) async fn refuse_volume_in_checkout(
        &self,
        project_name: &str,
        model: &yaml_serde::Value,
        volume: &str,
        location: &Path,
    ) -> Result<(), ComposeError> {
        let Ok(docker) = self.require_docker() else {
            return Ok(());
        };
        let name = model
            .get("volumes")
            .and_then(|volumes| volumes.get(volume))
            .and_then(|definition| definition.get("name"))
            .and_then(yaml_serde::Value::as_str)
            .map_or_else(|| format!("{project_name}_{volume}"), str::to_string);
        let existing = match tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.inspect_volume(&name),
        )
        .await
        {
            Ok(Ok(existing)) => existing,
            Ok(Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            })) => return Ok(()),
            Ok(Err(error)) => {
                return Err(ComposeError::Docker(format!(
                    "inspect_volume '{name}' for '{project_name}': {error}"
                )))
            }
            Err(_) => {
                return Err(ComposeError::Docker(format!(
                    "inspecting volume '{name}' of '{project_name}' took longer than {}s",
                    CONTAINER_LIST_TIMEOUT.as_secs()
                )))
            }
        };
        let device = host_path(existing.options.get("device").map_or("", String::as_str));
        if !is_checkout_path(&device) {
            return Ok(());
        }
        let users = self.containers_of_volume(&name).await?;
        let mut commands = Vec::new();
        if !users.is_empty() {
            commands.push(format!("docker stop {}", names(&users)));
        }
        let mut caution = "";
        match find(&device) {
            Found::Gone | Found::EmptyDirectory => {}
            Found::Directory | Found::File | Found::Unreadable(_) => {
                if location.exists() {
                    caution = " There already are files in that volume's new place, so Temps \
                               proposes no copy";
                } else {
                    self.create_binds_dir(project_name).await?;
                    commands.push(copy_command(&device, location));
                }
            }
            Found::Unusual(_) => {
                caution = " Temps proposes no copy, because a symbolic link is involved: look at \
                           what is there first";
            }
        }
        if !users.is_empty() {
            commands.push(format!("docker rm {}", names(&users)));
        }
        commands.push(format!("docker volume rm {}", quoted(Path::new(&name))));
        Err(ComposeError::VolumesInCheckout {
            project: project_name.to_string(),
            details: format!(
                "named volume '{volume}' was created with the directory {}, in the checkout of an \
                 earlier deployment, and Docker keeps using it. Temps does not copy or delete its \
                 files. The running stack was left as it is.{caution} To go on, on the machine that \
                 runs the stack and as root, stop the containers that use it, because a copy of \
                 files that are being written, above all of a database, can be unusable; copy the \
                 files to {}; and remove the volume, which does not delete the directory:\n\n  \
                 {}\n\nThen deploy again",
                device.display(),
                location.display(),
                // Nothing is removed unless everything before it worked.
                commands.join(" && ")
            ),
        })
    }

    async fn containers_of_volume(&self, volume: &str) -> Result<BTreeSet<String>, ComposeError> {
        let docker = self.require_docker()?;
        let filters = HashMap::from([("volume".to_string(), vec![volume.to_string()])]);
        let options = bollard::query_parameters::ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let containers = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.list_containers(Some(options)),
        )
        .await
        .map_err(|_| {
            ComposeError::Docker(format!(
                "listing the containers of volume '{volume}' took longer than {}s",
                CONTAINER_LIST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| {
            ComposeError::Docker(format!("list_containers for volume '{volume}': {error}"))
        })?;
        Ok(containers
            .into_iter()
            .filter_map(|container| container.names?.into_iter().next().or(container.id))
            .map(|name| name.trim_start_matches('/').to_string())
            .collect())
    }

    /// Compose services whose containers mount a deployment checkout that no
    /// longer exists, as `(project, service, target)`: stacks started by a
    /// version that mounted the checkout itself. Redeploying moves their
    /// volumes; until then a restart gives them an empty directory.
    pub async fn services_mounting_removed_checkouts(
        &self,
    ) -> Result<Vec<(String, String, String)>, ComposeError> {
        let docker = self.require_docker()?;
        let filters = HashMap::from([(
            "label".to_string(),
            vec![
                "sh.temps.managed=true".to_string(),
                COMPOSE_PROJECT_LABEL.to_string(),
            ],
        )]);
        let options = bollard::query_parameters::ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let containers = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.list_containers(Some(options)),
        )
        .await
        .map_err(|_| {
            ComposeError::Docker(format!(
                "listing Compose containers took longer than {}s",
                CONTAINER_LIST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| {
            ComposeError::Docker(format!("list_containers for Compose stacks: {error}"))
        })?;
        let mut affected = Vec::new();
        for container in containers {
            let labels = container.labels.unwrap_or_default();
            let (Some(project), Some(service)) = (
                labels.get(COMPOSE_PROJECT_LABEL),
                labels.get("com.docker.compose.service"),
            ) else {
                continue;
            };
            for mount in container.mounts.unwrap_or_default() {
                let (Some(source), Some(target)) = (mount.source, mount.destination) else {
                    continue;
                };
                let path = host_path(&source);
                if is_checkout_path(&path) && !path.exists() {
                    affected.push((project.clone(), service.clone(), target));
                }
            }
        }
        affected.sort();
        affected.dedup();
        Ok(affected)
    }

    /// Name every such service in the server log, once at startup: the stacks
    /// keep running, so nothing else says their volumes are gone.
    pub async fn warn_about_removed_checkouts(&self) {
        match self.services_mounting_removed_checkouts().await {
            Ok(affected) => {
                for (project, service, target) in affected {
                    warn!(
                        %project,
                        %service,
                        volume = %target,
                        "This Compose service mounts the checkout of an earlier deployment, which \
                         was removed: its files there are gone, and a container restart gives it \
                         an empty directory. Redeploy the environment to store the volume outside \
                         the checkout"
                    );
                }
            }
            Err(ComposeError::DockerUnavailable(_)) => {}
            Err(error) => {
                warn!(%error, "Could not check Compose services for removed checkouts")
            }
        }
    }
}
