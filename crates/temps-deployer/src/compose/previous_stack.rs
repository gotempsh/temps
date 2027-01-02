// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Making way for a new stack without giving up the running one.
//!
//! Its containers are stopped, not removed: Compose removes them itself when it
//! puts the new ones in their place. Until then a deployment that fails starts
//! exactly those containers again, which needs neither the checkout nor the
//! Compose files they came from, with the volumes as they were. Once a new
//! container has started it may have changed the data, so nothing is started
//! again from then on.
//!
//! What was stopped is recorded on disk, outside anything a container mounts,
//! so it can be started again whoever notices the failure.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use bollard::models::{ContainerSummary, ContainerSummaryStateEnum as State, HealthStatusEnum};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::bind_sources::previous::{StackState, CONTAINER_LIST_TIMEOUT};
use super::bind_sources::{storage_error, COMPOSE_FILES_DIR};
use super::public_ports::{stop_timeout_of, STOP_TIMEOUT};
use super::{ComposeError, ComposeExecutor, COMPOSE_PROJECT_LABEL};
use crate::docker::stop_request_client;

/// How long the containers others wait for get to become healthy again.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(120);

/// How long containers have to keep running to count as started again.
const SETTLE_TIME: Duration = Duration::from_secs(3);

const RECORDS_DIR: &str = ".stopped";

/// What became of the stack a deployment was to replace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum PreviousStack {
    /// There is none any more, or that is not known.
    #[default]
    Replaced,
    /// Its containers are as they were: nothing of it was running.
    NotRunning,
    /// It was stopped, and its containers run again.
    StartedAgain,
    /// It was stopped and could not be started again. Its containers are kept.
    /// There is no command when it cannot run as it was any more.
    Stopped { reason: String, command: String },
}

impl PreviousStack {
    /// Whether its containers are still there, so nothing may remove them.
    pub fn kept(&self) -> bool {
        *self != Self::Replaced
    }

    /// What to tell the operator.
    pub fn describe(&self) -> Option<String> {
        match self {
            Self::Replaced | Self::NotRunning => None,
            Self::StartedAgain => {
                Some("The previous stack was started again, with its data as it was".to_string())
            }
            Self::Stopped { reason, command } if command.is_empty() => Some(format!(
                "The application is STOPPED: its previous stack was stopped for this deployment \
                 and cannot be restarted as it was ({reason}). Its containers were kept and no \
                 data was deleted. It runs again once a deployment succeeds"
            )),
            Self::Stopped { reason, command } => Some(format!(
                "The application is STOPPED: its previous stack was stopped for this deployment \
                 and could not be started again ({reason}). Its containers were kept and no data \
                 was deleted. To start it, run this on the machine that runs the stack:\n\n  \
                 {command}\n"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoppedContainer {
    id: String,
    name: String,
    /// Not one that was only being restarted over and over.
    ran: bool,
    /// The containers that have to be healthy before it starts.
    after: Vec<String>,
    /// How long it gets to stop.
    #[serde(default = "default_stop_timeout")]
    stop_timeout: Duration,
}

fn default_stop_timeout() -> Duration {
    STOP_TIMEOUT
}

/// A volume a deployment is about to change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ChangedVolume {
    pub(super) storage: String,
    /// It did not exist.
    pub(super) was_new: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoppedStack {
    /// What it made way for.
    generation: String,
    /// Every container the project had, running or not, with its networks.
    containers: BTreeMap<String, BTreeMap<String, String>>,
    /// The running ones, in the order they are stopped: dependents first.
    running: Vec<Vec<StoppedContainer>>,
    /// Once they are about to be changed.
    changed_volumes: Vec<ChangedVolume>,
}

impl StoppedStack {
    fn had(&self, container: &ContainerSummary) -> bool {
        let id = container.id.as_ref();
        id.is_some_and(|id| self.containers.contains_key(id))
    }
}

impl ComposeExecutor {
    /// The project's containers, running or not, in the order they were
    /// created.
    pub(super) async fn project_containers(
        &self,
        project_name: &str,
    ) -> Result<Vec<ContainerSummary>, ComposeError> {
        let docker = self.require_docker()?;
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
        containers.sort_by_key(|container| container.created);
        Ok(containers)
    }

    /// Stop the running stack so that `generation`, which was prepared on this
    /// host, can take its place. Volumes and containers are kept. When this
    /// fails, or the stack wrote files in the meantime that the new one would
    /// start without ([`ComposeError::VolumesInCheckout`]), the stack is
    /// started again.
    pub async fn stop_for_generation(
        &self,
        project_name: &str,
        generation: &str,
    ) -> Result<(), ComposeError> {
        Self::validate_service_dir_name(generation)?;
        let containers = self.project_containers(project_name).await?;
        let stack = StoppedStack {
            generation: generation.to_string(),
            containers: containers
                .iter()
                .filter_map(|container| Some((container.id.clone()?, networks(container))))
                .collect(),
            running: stop_order(&containers, runs),
            changed_volumes: Vec::new(),
        };
        self.write_stopped(project_name, &stack).await?;
        let stopped = match self.stop_containers(project_name, &stack.running).await {
            Ok(()) => {
                // Now that nothing writes there.
                self.recheck_old_places(project_name, generation, &StackState::StoppedToLookAgain)
                    .await
            }
            Err(error) => Err(error),
        };
        match stopped {
            Ok(()) => {
                info!(project = %project_name, "Compose stack stopped (containers and volumes kept)");
                Ok(())
            }
            Err(error) => Err(self.give_back(project_name, generation, error).await.0),
        }
    }

    async fn stop_containers(
        &self,
        project_name: &str,
        levels: &[Vec<StoppedContainer>],
    ) -> Result<(), ComposeError> {
        let docker = self.require_docker()?;
        for level in levels {
            let stops = level.iter().map(|container| {
                let docker = stop_request_client(&docker, container.stop_timeout);
                async move {
                    let options = bollard::query_parameters::StopContainerOptions {
                        t: i32::try_from(container.stop_timeout.as_secs()).ok(),
                        signal: None,
                    };
                    docker
                        .stop_container(&container.id, Some(options))
                        .await
                        .map_err(|error| {
                            ComposeError::Docker(format!(
                                "stop_container '{}' of '{project_name}': {error}",
                                container.name
                            ))
                        })
                }
            });
            // All of them end before the stack may be started again.
            for stopped in futures::future::join_all(stops).await {
                stopped?;
            }
        }
        Ok(())
    }

    /// `error` ends a deployment that stopped the previous stack: start that
    /// again if it still can be, and say in the error what became of it.
    pub(super) async fn give_back(
        &self,
        project_name: &str,
        generation: &str,
        error: ComposeError,
    ) -> (ComposeError, PreviousStack) {
        let previous = self.restore_previous_stack(project_name, generation).await;
        (error.with_previous_stack(&previous), previous)
    }

    /// Undo what a deployment did to the volumes and start the containers it
    /// stopped. Does nothing once a container of the new stack has started, and
    /// may be repeated.
    pub async fn restore_previous_stack(
        &self,
        project_name: &str,
        generation: &str,
    ) -> PreviousStack {
        let stack = match self.read_stopped(project_name).await {
            Ok(Some(stack)) if stack.generation == generation => stack,
            Ok(_) => return PreviousStack::Replaced,
            Err(error) => {
                // It may have been stopped for this deployment: nothing of it
                // may be removed on a guess.
                warn!(project = %project_name, %error, "Cannot tell whether a stack was stopped for this deployment");
                return self.kept_without_a_record(project_name, &error).await;
            }
        };
        let restored = self.try_restore(project_name, &stack).await;
        match &restored {
            PreviousStack::StartedAgain => {
                info!(project = %project_name, generation = %generation, "The previous Compose stack was started again")
            }
            PreviousStack::Stopped { reason, .. } => {
                tracing::error!(project = %project_name, generation = %generation, %reason, "The previous Compose stack could not be started again")
            }
            PreviousStack::Replaced | PreviousStack::NotRunning => {}
        }
        restored
    }

    /// What was stopped cannot be read, so nothing is done to it. It is not
    /// known to be replaced, so nothing of it may be removed either.
    async fn kept_without_a_record(
        &self,
        project_name: &str,
        error: &ComposeError,
    ) -> PreviousStack {
        match self.project_containers(project_name).await {
            Ok(containers) => without_a_record(&containers, error),
            Err(_) => PreviousStack::Stopped {
                reason: format!(
                    "Temps cannot tell whether it was stopped, because its record cannot be read: \
                     {error}"
                ),
                command: format!("docker compose -p {project_name} start"),
            },
        }
    }

    async fn try_restore(&self, project_name: &str, stack: &StoppedStack) -> PreviousStack {
        if stack.containers.is_empty() {
            return PreviousStack::Replaced;
        }
        // Docker would start a container whose directory is gone, with an empty
        // one that it makes where the checkout was.
        let (lost, unknown) = match self.mounts_of_removed_checkouts(project_name).await {
            Ok(lost) => (lost, None),
            Err(error) => (BTreeMap::new(), Some(error)),
        };
        // Dependencies first.
        let order = || {
            let running = stack.running.iter().rev().flatten();
            running.filter(|container| !lost.contains_key(&container.name))
        };
        let startable: Vec<&str> = order().map(|container| container.name.as_str()).collect();
        let command = match startable.as_slice() {
            [] => String::new(),
            names => format!("docker start {}", names.join(" ")),
        };
        let stopped = |reason: String, command: String| PreviousStack::Stopped { reason, command };
        let nothing_ran = stack.running.is_empty();
        if let Some(error) = unknown {
            return stopped(error.to_string(), command);
        }
        let candidates = match self.candidates_if_restorable(project_name, stack).await {
            Ok(Some(candidates)) => candidates,
            Ok(None) => return PreviousStack::Replaced,
            Err(error) => return stopped(error.to_string(), command),
        };
        let docker = match self.require_docker() {
            Ok(docker) => docker,
            Err(error) => return stopped(error.to_string(), command),
        };
        for id in candidates {
            // Never started, so it holds nothing. Not forced: if it runs after
            // all, it stays.
            let options = bollard::query_parameters::RemoveContainerOptions::default();
            if let Err(error) = docker.remove_container(&id, Some(options)).await {
                let reason =
                    format!("removing the new container '{id}' that never started: {error}");
                return stopped(reason, command);
            }
        }
        if !stack.changed_volumes.is_empty() {
            if let Err(undone) = self
                .undo_bind_seeds(project_name, &stack.changed_volumes)
                .await
            {
                let command = match undone.put_back {
                    Some(put_back) if command.is_empty() => put_back,
                    Some(put_back) => format!("{put_back} && {command}"),
                    None => command,
                };
                return stopped(undone.error.to_string(), command);
            }
            let undone = StoppedStack {
                changed_volumes: Vec::new(),
                ..stack.clone()
            };
            if let Err(error) = self.write_stopped(project_name, &undone).await {
                // Undoing it again would find nothing to do.
                warn!(project = %project_name, %error, "Could not record that volumes were put back");
            }
        }
        if nothing_ran {
            return PreviousStack::NotRunning;
        }
        let mut failures: Vec<String> = stack
            .running
            .iter()
            .flatten()
            .filter_map(|container| lost.get(&container.name))
            .cloned()
            .collect();
        let lost_reasons = failures.len();
        let deadline = tokio::time::Instant::now() + HEALTH_TIMEOUT;
        for container in order() {
            for dependency in &container.after {
                wait_until_healthy(&docker, dependency, deadline).await;
            }
            if let Err(error) = docker.start_container(&container.id, None).await {
                failures.push(format!("starting '{}': {error}", container.name));
            }
        }
        if failures.is_empty() {
            tokio::time::sleep(SETTLE_TIME).await;
            for container in order().filter(|container| container.ran) {
                failures.extend(why_not_running(&docker, container).await);
            }
        }
        if failures.is_empty() {
            return PreviousStack::StartedAgain;
        }
        let only_lost = failures.len() == lost_reasons;
        let command = if only_lost { String::new() } else { command };
        stopped(failures.join("; "), command)
    }

    /// The containers of the stack that was stopped for `generation`, without
    /// those of the new one that could not be removed. When what was stopped is
    /// not known, any of them may belong to it.
    pub(super) async fn containers_of_previous_stack(
        &self,
        project_name: &str,
        generation: &str,
    ) -> Result<Vec<ContainerSummary>, ComposeError> {
        let mut containers = self.project_containers(project_name).await?;
        match self.read_stopped(project_name).await {
            Ok(Some(stack)) if stack.generation == generation => {
                containers.retain(|container| stack.had(container));
            }
            Ok(_) => {}
            Err(error) => {
                warn!(project = %project_name, %error, "Cannot tell the containers of the previous Compose stack from those of the failed deployment");
            }
        }
        Ok(containers)
    }

    /// The containers of the new stack, if they can be given up for the old
    /// ones: none of them has started, and the old ones are all there and on
    /// the networks they were on.
    async fn candidates_if_restorable(
        &self,
        project_name: &str,
        stack: &StoppedStack,
    ) -> Result<Option<Vec<String>>, ComposeError> {
        let mut candidates = Vec::new();
        let mut found = BTreeSet::new();
        for container in self.project_containers(project_name).await? {
            let Some(id) = container.id.clone() else {
                continue;
            };
            match stack.containers.get(&id) {
                Some(before) if *before == networks(&container) => {
                    found.insert(id);
                }
                Some(_) => return Ok(None),
                None if container.state == Some(State::CREATED) => candidates.push(id),
                None => return Ok(None),
            }
        }
        Ok((found.len() == stack.containers.len()).then_some(candidates))
    }

    /// The volumes are about to be changed for `generation`: from here on
    /// starting the previous stack again takes undoing that first.
    pub(super) async fn record_volume_changes(
        &self,
        project_name: &str,
        generation: &str,
        changed_volumes: Vec<ChangedVolume>,
    ) -> Result<(), ComposeError> {
        match self.read_stopped(project_name).await? {
            Some(mut stack) if stack.generation == generation => {
                stack.changed_volumes = changed_volumes;
                self.write_stopped(project_name, &stack).await
            }
            _ => Ok(()),
        }
    }

    /// The new stack is up: remove what Compose left of the previous one, such
    /// as services that are no longer enabled.
    pub(super) async fn remove_rest_of_previous_stack(&self, project_name: &str, generation: &str) {
        let removed = async {
            let Some(stack) = self.read_stopped(project_name).await? else {
                return Ok(());
            };
            if stack.generation != generation {
                return Ok(());
            }
            let docker = self.require_docker()?;
            for container in self.project_containers(project_name).await? {
                let Some(id) = container.id else { continue };
                if !stack.containers.contains_key(&id) {
                    continue;
                }
                let options = bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                };
                docker
                    .remove_container(&id, Some(options))
                    .await
                    .map_err(|error| {
                        ComposeError::Docker(format!(
                            "remove_container '{id}' of '{project_name}': {error}"
                        ))
                    })?;
            }
            self.forget_stopped(project_name).await
        };
        let removed: Result<(), ComposeError> = removed.await;
        if let Err(error) = removed {
            warn!(project = %project_name, %error, "Could not remove what is left of the previous Compose stack");
        }
    }

    /// Networks from a Compose version that does not record their settings are
    /// not brought up to date by `docker compose up`.
    pub(super) async fn has_networks_compose_would_not_update(
        &self,
        project_name: &str,
    ) -> Result<bool, ComposeError> {
        let filters = HashMap::from([(
            "label".to_string(),
            vec![format!("{COMPOSE_PROJECT_LABEL}={project_name}")],
        )]);
        let options = bollard::query_parameters::ListNetworksOptions {
            filters: Some(filters),
        };
        let networks = self
            .require_docker()?
            .list_networks(Some(options))
            .await
            .map_err(|error| {
                ComposeError::Docker(format!("list_networks for '{project_name}': {error}"))
            })?;
        Ok(networks.iter().any(|network| {
            !network
                .labels
                .as_ref()
                .is_some_and(|labels| labels.contains_key("com.docker.compose.config-hash"))
        }))
    }

    /// The TCP ports a container publishes now, as `(container port, host
    /// port)`. Docker may choose others each time it is started.
    pub async fn published_ports(
        &self,
        container_id: &str,
    ) -> Result<Vec<(u16, u16)>, ComposeError> {
        let container = self
            .require_docker()?
            .inspect_container(container_id, None)
            .await
            .map_err(|error| {
                ComposeError::Docker(format!("inspect_container '{container_id}': {error}"))
            })?;
        let ports = container
            .network_settings
            .and_then(|settings| settings.ports)
            .unwrap_or_default();
        Ok(ports
            .into_iter()
            .filter_map(|(port, bindings)| {
                let container_port = port.strip_suffix("/tcp")?.parse().ok()?;
                let host_port = bindings?.first()?.host_port.as_ref()?.parse().ok()?;
                Some((container_port, host_port))
            })
            .collect())
    }

    fn stopped_path(&self, project_name: &str) -> PathBuf {
        self.data_dir
            .join(COMPOSE_FILES_DIR)
            .join(RECORDS_DIR)
            .join(format!("{project_name}.json"))
    }

    async fn read_stopped(&self, project_name: &str) -> Result<Option<StoppedStack>, ComposeError> {
        let path = self.stopped_path(project_name);
        match tokio::fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| storage_error(&path, error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage_error(&path, error)),
        }
    }

    async fn write_stopped(
        &self,
        project_name: &str,
        stack: &StoppedStack,
    ) -> Result<(), ComposeError> {
        let path = self.stopped_path(project_name);
        let bytes = serde_json::to_vec(stack).map_err(|error| storage_error(&path, error))?;
        let temporary = path.with_extension("json.new");
        let write = async {
            tokio::fs::create_dir_all(self.data_dir.join(COMPOSE_FILES_DIR).join(RECORDS_DIR))
                .await?;
            tokio::fs::write(&temporary, &bytes).await?;
            tokio::fs::rename(&temporary, &path).await
        };
        write.await.map_err(|error| storage_error(&path, error))?;
        Self::set_mode(&self.data_dir.join(COMPOSE_FILES_DIR), 0o700).await
    }

    /// Nothing can be started again any more.
    pub(super) async fn forget_stopped(&self, project_name: &str) -> Result<(), ComposeError> {
        let path = self.stopped_path(project_name);
        match tokio::fs::remove_file(&path).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(storage_error(&path, error))
            }
            _ => Ok(()),
        }
    }
}

fn networks(container: &ContainerSummary) -> BTreeMap<String, String> {
    container
        .network_settings
        .iter()
        .flat_map(|settings| settings.networks.iter().flatten())
        .map(|(name, endpoint)| {
            (
                name.clone(),
                endpoint.network_id.clone().unwrap_or_default(),
            )
        })
        .collect()
}

/// The running containers, those that depend on others before them.
fn stop_order(
    containers: &[ContainerSummary],
    included: impl Fn(&ContainerSummary) -> bool,
) -> Vec<Vec<StoppedContainer>> {
    let label = |container: &ContainerSummary, name: &str| {
        container
            .labels
            .as_ref()
            .and_then(|labels| labels.get(name))
            .cloned()
            .unwrap_or_default()
    };
    let mut left: Vec<(StoppedContainer, String, BTreeSet<String>)> = containers
        .iter()
        .filter(|container| included(container))
        .filter_map(|container| {
            let id = container.id.clone()?;
            let name = container
                .names
                .iter()
                .flatten()
                .next()
                .map_or(id.clone(), |name| name.trim_start_matches('/').to_string());
            // "db:service_healthy:true,cache:service_started:false"
            let dependencies = label(container, "com.docker.compose.depends_on");
            let (mut needs, mut healthy) = (BTreeSet::new(), BTreeSet::new());
            for entry in dependencies.split(',') {
                let mut parts = entry.split(':');
                let needed = parts.next().unwrap_or_default().to_string();
                if parts.next() == Some("service_healthy") {
                    healthy.insert(needed.clone());
                }
                needs.insert(needed);
            }
            let after = containers
                .iter()
                .filter(|other| {
                    included(other) && healthy.contains(&label(other, "com.docker.compose.service"))
                })
                .filter_map(|other| other.id.clone())
                .collect();
            let service = label(container, "com.docker.compose.service");
            let stopped = StoppedContainer {
                id,
                name,
                ran: container.state == Some(State::RUNNING),
                after,
                stop_timeout: stop_timeout_of(container.labels.as_ref()),
            };
            Some((stopped, service, needs))
        })
        .collect();
    let mut levels = Vec::new();
    while !left.is_empty() {
        let needed: BTreeSet<String> = left
            .iter()
            .flat_map(|(_, service, needs)| needs.iter().filter(move |need| *need != service))
            .cloned()
            .collect();
        let (mut later, mut now): (Vec<_>, Vec<_>) = left
            .into_iter()
            .partition(|(_, service, _)| needed.contains(service));
        if now.is_empty() {
            // Compose refuses cycles; whatever wrote these labels did not.
            now = std::mem::take(&mut later);
        }
        levels.push(now.into_iter().map(|(container, ..)| container).collect());
        left = later;
    }
    levels
}

/// What became of a stack whose record cannot be read, from its containers:
/// those that ran and are stopped now are named, also when others still run.
fn without_a_record(containers: &[ContainerSummary], error: &ComposeError) -> PreviousStack {
    if containers.is_empty() {
        return PreviousStack::Replaced;
    }
    // Never started, so nothing of the application stopped with them.
    let stopped =
        |container: &ContainerSummary| !runs(container) && container.state != Some(State::CREATED);
    let names: Vec<String> = stop_order(containers, stopped)
        .into_iter()
        .rev()
        .flatten()
        .map(|container| container.name)
        .collect();
    if names.is_empty() {
        return PreviousStack::NotRunning;
    }
    let others = if containers.iter().any(runs) {
        ", while the others still run"
    } else {
        ""
    };
    PreviousStack::Stopped {
        reason: format!(
            "Temps cannot tell whether it was stopped, because its record cannot be read \
             ({error}). These containers are stopped{others}: {}. One that only runs once may \
             have ended by itself",
            names.join(", ")
        ),
        command: format!("docker start {}", names.join(" ")),
    }
}

/// A state that is not known may be running.
fn runs(container: &ContainerSummary) -> bool {
    !matches!(
        container.state,
        Some(State::EXITED | State::CREATED | State::DEAD | State::REMOVING)
    )
}

/// Wait for a container that was started again, but not for longer than it runs:
/// what depends on it is started in any case, as after a restart of the host.
async fn wait_until_healthy(docker: &bollard::Docker, id: &str, deadline: tokio::time::Instant) {
    let healthy = async {
        while let Ok(container) = docker.inspect_container(id, None).await {
            let state = container.state.unwrap_or_default();
            let health = state.health.and_then(|health| health.status);
            let waiting = matches!(
                health,
                Some(HealthStatusEnum::STARTING | HealthStatusEnum::UNHEALTHY)
            );
            if !waiting || state.running != Some(true) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    if tokio::time::timeout_at(deadline, healthy).await.is_err() {
        warn!(container = %id, "A container of the previous Compose stack is not healthy yet; what depends on it is started anyway");
    }
}

async fn why_not_running(docker: &bollard::Docker, container: &StoppedContainer) -> Option<String> {
    let state = match docker.inspect_container(&container.id, None).await {
        Ok(found) => found.state.unwrap_or_default(),
        Err(error) => return Some(format!("looking at '{}': {error}", container.name)),
    };
    if state.running == Some(true) && state.restarting != Some(true) {
        return None;
    }
    Some(format!(
        "'{}' was started, but ended with exit code {}",
        container.name,
        state.exit_code.unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record that cannot be read does not let anything remove the stack.
    #[tokio::test]
    async fn an_unreadable_record_keeps_the_previous_stack() {
        let data_dir = tempfile::tempdir().unwrap();
        let handle = temps_core::docker_handle::DockerHandle::disabled("test", "no Docker here");
        let executor = ComposeExecutor::new_with_handle(
            std::sync::Arc::new(handle),
            data_dir.path().to_path_buf(),
        );
        let record = executor.stopped_path("temps-1-2");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, b"{ not json").unwrap();

        let previous = executor
            .restore_previous_stack("temps-1-2", "generation")
            .await;

        assert!(previous.kept(), "{previous:?}");
        match previous {
            PreviousStack::Stopped { reason, command } => {
                assert!(reason.contains("cannot be read"), "{reason}");
                assert_eq!(command, "docker compose -p temps-1-2 start");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Docker answers a stop once the container has exited, which for a game
    /// saving its world can be long after any other request would be given up.
    #[tokio::test]
    async fn a_stop_may_take_longer_than_any_other_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0u8; 4096]).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = socket
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await;
        });
        // One second stands in for the two minutes of the real client.
        let docker =
            bollard::Docker::connect_with_http(&url, 1, bollard::API_DEFAULT_VERSION).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let executor =
            ComposeExecutor::new(std::sync::Arc::new(docker), directory.path().to_path_buf());
        let game = StoppedContainer {
            id: "game".to_string(),
            name: "game".to_string(),
            ran: true,
            after: Vec::new(),
            stop_timeout: Duration::from_secs(600),
        };
        executor
            .stop_containers("temps-1-2", &[vec![game]])
            .await
            .expect("it is still saving, not stuck");
    }

    /// A Docker API that answers every request with `body`.
    async fn docker_answering(body: String) -> bollard::Docker {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0u8; 4096]).await;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        bollard::Docker::connect_with_http(&url, 5, bollard::API_DEFAULT_VERSION).unwrap()
    }

    /// A container of the failed deployment that could not be removed does not
    /// keep the providers only that deployment had.
    #[tokio::test]
    async fn only_the_previous_stack_keeps_its_providers() {
        let of = |id: &str, provider: &str| {
            serde_json::json!({
                "Id": id,
                "Labels": {
                    "com.docker.compose.service": "app",
                    "com.docker.compose.project.working_dir": "/checkout",
                    "com.docker.compose.project.config_files": "/prepared/docker-compose.yml",
                    (super::super::stop_hooks::ON_STOP_LABEL): serde_json::json!({
                        "service": {},
                        "providers": {provider: {"provider": {"type": "model"}}},
                    }).to_string(),
                },
            })
        };
        let containers = serde_json::json!([of("old", "shared"), of("new", "added")]);
        let docker = docker_answering(containers.to_string()).await;
        let data_dir = tempfile::tempdir().unwrap();
        let executor =
            ComposeExecutor::new(std::sync::Arc::new(docker), data_dir.path().to_path_buf());
        let stack = StoppedStack {
            generation: "generation".to_string(),
            containers: BTreeMap::from([("old".to_string(), BTreeMap::new())]),
            running: Vec::new(),
            changed_volumes: Vec::new(),
        };
        executor.write_stopped("temps-1-2", &stack).await.unwrap();

        let in_use = async |generation: &str| -> Vec<String> {
            let in_use = executor.providers_in_use("temps-1-2", generation).await;
            let mut names: Vec<String> = in_use.unwrap().unwrap().keys().cloned().collect();
            names.sort();
            names
        };

        assert_eq!(in_use("generation").await, ["shared"]);
        // Stopped for some other deployment: which are its containers is not
        // known, and none of them may lose a provider.
        assert_eq!(in_use("another").await, ["added", "shared"]);
    }

    fn container(service: &str, state: State, depends_on: &str) -> ContainerSummary {
        ContainerSummary {
            id: Some(format!("{service}-id")),
            names: Some(vec![format!("/{service}-1")]),
            state: Some(state),
            labels: Some(HashMap::from([
                (
                    "com.docker.compose.service".to_string(),
                    service.to_string(),
                ),
                (
                    "com.docker.compose.depends_on".to_string(),
                    depends_on.to_string(),
                ),
            ])),
            ..Default::default()
        }
    }

    fn names(containers: &[ContainerSummary]) -> Vec<Vec<String>> {
        stop_order(containers, runs)
            .into_iter()
            .map(|level| level.into_iter().map(|container| container.name).collect())
            .collect()
    }

    #[test]
    fn what_depends_on_others_stops_before_them_and_only_what_runs() {
        assert_eq!(
            names(&[
                container("db", State::RUNNING, ""),
                container("migrate", State::EXITED, "db:service_started:false"),
                container("cache", State::PAUSED, ""),
                container(
                    "web",
                    State::RESTARTING,
                    "db:service_healthy:true,cache:service_started:false"
                ),
                container("proxy", State::RUNNING, "web:service_started:false"),
            ]),
            [vec!["proxy-1"], vec!["web-1"], vec!["db-1", "cache-1"]]
        );
    }

    #[test]
    fn only_a_healthy_dependency_is_waited_for() {
        let levels = stop_order(
            &[
                container("db", State::RUNNING, ""),
                container("cache", State::RUNNING, ""),
                container("looping", State::RESTARTING, ""),
                container(
                    "web",
                    State::RUNNING,
                    "db:service_healthy:true,cache:service_started:false",
                ),
            ],
            runs,
        );
        for container in levels.iter().flatten() {
            let expected: &[&str] = match container.name.as_str() {
                "web-1" => &["db-id"],
                _ => &[],
            };
            assert_eq!(container.after, expected, "{}", container.name);
            assert_eq!(container.ran, container.name != "looping-1");
        }
    }

    #[test]
    fn a_cycle_of_dependencies_still_stops() {
        assert_eq!(
            names(&[
                container("a", State::RUNNING, "b:service_started:false"),
                container("b", State::RUNNING, "a:service_started:false"),
            ]),
            [vec!["a-1", "b-1"]]
        );
        assert!(names(&[]).is_empty());
    }

    #[test]
    fn only_a_stack_that_could_not_be_started_again_comes_with_a_command() {
        let stopped = PreviousStack::Stopped {
            reason: "starting 'db-1': no space left".to_string(),
            command: "docker start db-1 web-1".to_string(),
        };
        let text = stopped.describe().unwrap();
        assert!(text.contains("STOPPED"), "{text}");
        assert!(text.contains("no space left"), "{text}");
        assert!(text.contains("\n  docker start db-1 web-1\n"), "{text}");
        assert!(stopped.kept());
        assert!(PreviousStack::NotRunning.kept() && PreviousStack::StartedAgain.kept());
        assert!(!PreviousStack::Replaced.kept());
        assert_eq!(PreviousStack::Replaced.describe(), None);
        assert!(!PreviousStack::StartedAgain
            .describe()
            .unwrap()
            .contains("docker start"));
    }

    /// Without a record, what is stopped is named even when the rest runs.
    #[test]
    fn without_a_record_the_stopped_containers_are_named() {
        let error = ComposeError::Docker("unreadable".to_string());
        let partly = without_a_record(
            &[
                container("db", State::EXITED, ""),
                container("web", State::RUNNING, "db:service_started:false"),
                container("new", State::CREATED, ""),
            ],
            &error,
        );
        let PreviousStack::Stopped { reason, command } = &partly else {
            panic!("{partly:?}");
        };
        assert_eq!(command, "docker start db-1");
        assert!(
            reason.contains("db-1") && reason.contains("others still run"),
            "{reason}"
        );
        assert!(partly.kept());

        let all = without_a_record(
            &[
                container("db", State::EXITED, ""),
                container("web", State::EXITED, "db:service_started:false"),
            ],
            &error,
        );
        let PreviousStack::Stopped { command, .. } = &all else {
            panic!("{all:?}");
        };
        assert_eq!(command, "docker start db-1 web-1");

        let running = [container("web", State::RUNNING, "")];
        assert_eq!(
            without_a_record(&running, &error),
            PreviousStack::NotRunning
        );
        let only_new = [container("new", State::CREATED, "")];
        assert_eq!(
            without_a_record(&only_new, &error),
            PreviousStack::NotRunning
        );
        assert_eq!(without_a_record(&[], &error), PreviousStack::Replaced);
    }

    #[test]
    fn a_stack_that_cannot_run_as_it_was_comes_without_a_command() {
        let stopped = PreviousStack::Stopped {
            reason: "'web-1' mounts '/data' from a checkout that is gone".to_string(),
            command: String::new(),
        };
        let text = stopped.describe().unwrap();
        assert!(text.contains("STOPPED"), "{text}");
        assert!(text.contains("cannot be restarted"), "{text}");
        assert!(text.contains("that is gone"), "{text}");
        assert!(!text.contains("run this"), "{text}");
        assert!(stopped.kept());
    }

    /// A worker from before this says nothing about it.
    #[test]
    fn an_answer_without_it_means_replaced() {
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            previous_stack: PreviousStack,
        }
        let answer: Answer = serde_json::from_str("{}").unwrap();
        assert_eq!(answer.previous_stack, PreviousStack::Replaced);
        let stopped = PreviousStack::Stopped {
            reason: "r".to_string(),
            command: "c".to_string(),
        };
        let json = serde_json::to_string(&stopped).unwrap();
        assert_eq!(json, r#"{"state":"stopped","reason":"r","command":"c"}"#);
        assert_eq!(
            serde_json::from_str::<PreviousStack>(&json).unwrap(),
            stopped
        );
    }
}
