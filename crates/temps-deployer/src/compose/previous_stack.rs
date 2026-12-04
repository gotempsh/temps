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

use bollard::models::{
    ContainerState, ContainerStateStatusEnum as Status, ContainerSummary,
    ContainerSummaryStateEnum as State, HealthStatusEnum as Health,
};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::{info, warn};

use super::bind_sources::previous::{StackState, CONTAINER_LIST_TIMEOUT};
use super::bind_sources::{storage_error, COMPOSE_FILES_DIR};
use super::{ComposeError, ComposeExecutor, COMPOSE_PROJECT_LABEL};

/// How long a container gets to stop, as `docker compose down` gives it.
const STOP_TIMEOUT_SECONDS: i32 = 30;

const RECORDS_DIR: &str = ".stopped";

/// How long starting a stack again waits, in all, for what its containers
/// depend on. They are started then all the same: that serves more than
/// nothing, and it is how they ran.
const DEPENDENCY_TIMEOUT: Duration = Duration::from_secs(120);

/// How long containers that were started again are watched.
const SETTLE_TIME: Duration = Duration::from_secs(5);

const POLL_INTERVAL: Duration = Duration::from_millis(500);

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
    #[serde(default)]
    service: String,
    /// What it waits for before it starts, by service.
    #[serde(default)]
    conditions: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoppedStack {
    /// What it made way for.
    generation: String,
    /// Every container the project had, running or not, with its networks.
    containers: BTreeMap<String, BTreeMap<String, String>>,
    /// The running ones, in the order they are stopped: dependents first.
    running: Vec<Vec<StoppedContainer>>,
    /// Once the volumes are about to be changed: those that did not exist.
    new_volumes: Option<Vec<String>>,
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
            running: stop_order(&containers),
            new_volumes: None,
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
                let docker = docker.clone();
                async move {
                    let options = bollard::query_parameters::StopContainerOptions {
                        t: Some(STOP_TIMEOUT_SECONDS),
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
                warn!(project = %project_name, %error, "Cannot tell whether a stack was stopped for this deployment");
                return PreviousStack::Replaced;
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

    async fn try_restore(&self, project_name: &str, stack: &StoppedStack) -> PreviousStack {
        if stack.containers.is_empty() {
            return PreviousStack::Replaced;
        }
        // Dependencies first.
        let order = || stack.running.iter().rev().flatten();
        let command = format!(
            "docker start {}",
            order()
                .map(|container| container.name.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        );
        let stopped = |reason: String, command: String| PreviousStack::Stopped { reason, command };
        let nothing_ran = stack.running.is_empty();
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
        if let Some(new_volumes) = &stack.new_volumes {
            if let Err(undone) = self
                .undo_bind_seeds(project_name, &stack.generation, new_volumes)
                .await
            {
                let command = match undone.put_back {
                    Some(put_back) => format!("{put_back} && {command}"),
                    None => command,
                };
                return stopped(undone.error.to_string(), command);
            }
            let undone = StoppedStack {
                new_volumes: None,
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
        let mut failures = Vec::new();
        let deadline = Instant::now() + DEPENDENCY_TIMEOUT;
        for level in stack.running.iter().rev() {
            self.wait_for_dependencies(level, stack, deadline).await;
            for container in level {
                if let Err(error) = docker.start_container(&container.id, None).await {
                    failures.push(format!("starting '{}': {error}", container.name));
                }
            }
        }
        if failures.is_empty() {
            failures = self.containers_that_ended(stack).await;
        }
        if failures.is_empty() {
            PreviousStack::StartedAgain
        } else {
            stopped(failures.join("; "), command)
        }
    }

    /// Wait until what the containers of `level` depend on is as they need it,
    /// as Compose does when it starts them.
    async fn wait_for_dependencies(
        &self,
        level: &[StoppedContainer],
        stack: &StoppedStack,
        deadline: Instant,
    ) {
        let conditions: BTreeSet<(&str, &str)> = level
            .iter()
            .flat_map(|container| &container.conditions)
            .map(|(service, condition)| (service.as_str(), condition.as_str()))
            .collect();
        for (service, condition) in conditions {
            let dependencies = stack.running.iter().flatten();
            for dependency in dependencies.filter(|container| container.service == service) {
                loop {
                    let met = match self.container_state(&dependency.id).await {
                        Ok(state) => condition_met(condition, &state),
                        Err(error) => Some(Err(error.to_string())),
                    };
                    let late = Instant::now() >= deadline;
                    let problem = match met {
                        Some(Ok(())) => break,
                        Some(Err(problem)) => problem,
                        None if late => "it took too long".to_string(),
                        None => {
                            tokio::time::sleep(POLL_INTERVAL).await;
                            continue;
                        }
                    };
                    warn!(container = %dependency.name, %condition, %problem, "Starting containers again although what they depend on is not as they need it");
                    break;
                }
            }
        }
    }

    /// Watch containers that were started again for a moment, and say which of
    /// them do not go on running. One that succeeded had only that to do.
    async fn containers_that_ended(&self, stack: &StoppedStack) -> Vec<String> {
        let deadline = Instant::now() + SETTLE_TIME;
        loop {
            let mut failures = Vec::new();
            for container in stack.running.iter().flatten() {
                match self.container_state(&container.id).await {
                    Ok(state) => failures.extend(
                        why_ended(&state).map(|reason| format!("'{}' {reason}", container.name)),
                    ),
                    Err(error) => failures.push(error.to_string()),
                }
            }
            if !failures.is_empty() || Instant::now() >= deadline {
                return failures;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn container_state(&self, id: &str) -> Result<ContainerState, ComposeError> {
        let inspected = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            self.require_docker()?.inspect_container(id, None),
        )
        .await
        .map_err(|_| {
            ComposeError::Docker(format!(
                "inspect_container '{id}' took longer than {}s",
                CONTAINER_LIST_TIMEOUT.as_secs()
            ))
        })?;
        inspected
            .map(|container| container.state.unwrap_or_default())
            .map_err(|error| ComposeError::Docker(format!("inspect_container '{id}': {error}")))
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
        new_volumes: Vec<String>,
    ) -> Result<(), ComposeError> {
        match self.read_stopped(project_name).await? {
            Some(mut stack) if stack.generation == generation => {
                stack.new_volumes = Some(new_volumes);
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

/// Whether a container is as another one that waits for `condition` needs it.
/// Nothing when that can still become so, and an error when it will not.
fn condition_met(condition: &str, state: &ContainerState) -> Option<Result<(), String>> {
    match condition {
        "service_healthy" => {
            if let Some(reason) = why_ended(state) {
                return Some(Err(reason));
            }
            match state.health.as_ref().and_then(|health| health.status) {
                Some(Health::STARTING) => None,
                Some(Health::UNHEALTHY) => Some(Err("is unhealthy".to_string())),
                Some(Health::HEALTHY | Health::NONE | Health::EMPTY) | None => Some(Ok(())),
            }
        }
        "service_completed_successfully" => match why_ended(state) {
            Some(reason) => Some(Err(reason)),
            None if state.status == Some(Status::EXITED) => Some(Ok(())),
            None => None,
        },
        _ => Some(Ok(())),
    }
}

/// Why a container that was started does not run, unless it succeeded.
fn why_ended(state: &ContainerState) -> Option<String> {
    let code = state.exit_code.unwrap_or_default();
    match state.status {
        Some(Status::EXITED) if code == 0 => None,
        Some(Status::EXITED) => Some(format!(
            "exited with code {code} after it was started again"
        )),
        Some(Status::DEAD) => Some("is dead after it was started again".to_string()),
        Some(Status::RESTARTING) => Some(format!(
            "keeps restarting after it was started again (exit code {code})"
        )),
        Some(
            Status::RUNNING
            | Status::CREATED
            | Status::PAUSED
            | Status::STOPPING
            | Status::REMOVING
            | Status::EMPTY,
        )
        | None => None,
    }
}

/// The running containers, those that depend on others before them.
fn stop_order(containers: &[ContainerSummary]) -> Vec<Vec<StoppedContainer>> {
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
        .filter(|container| {
            // A state that is not known may be running.
            !matches!(
                container.state,
                Some(State::EXITED | State::CREATED | State::DEAD | State::REMOVING)
            )
        })
        .filter_map(|container| {
            let id = container.id.clone()?;
            let name = container
                .names
                .iter()
                .flatten()
                .next()
                .map_or(id.clone(), |name| name.trim_start_matches('/').to_string());
            // "db:service_healthy:true,cache:service_started:false"
            let conditions: BTreeMap<String, String> =
                label(container, "com.docker.compose.depends_on")
                    .split(',')
                    .filter_map(|entry| {
                        let mut parts = entry.split(':');
                        let service = parts.next().filter(|service| !service.is_empty())?;
                        let condition = parts.next().unwrap_or_default();
                        Some((service.to_string(), condition.to_string()))
                    })
                    .collect();
            let needs = conditions.keys().cloned().collect();
            let service = label(container, "com.docker.compose.service");
            let container = StoppedContainer {
                id,
                name,
                service: service.clone(),
                conditions,
            };
            Some((container, service, needs))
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

#[cfg(test)]
mod tests {
    use super::*;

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
        stop_order(containers)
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
    fn what_a_container_waits_for_is_kept_with_it() {
        let levels = stop_order(&[
            container("db", State::RUNNING, ""),
            container(
                "web",
                State::RUNNING,
                "db:service_healthy:true,job:service_completed_successfully:true",
            ),
        ]);
        assert!(levels[1][0].conditions.is_empty());
        let web = &levels[0][0];
        assert_eq!(web.service, "web");
        assert_eq!(web.conditions["db"], "service_healthy");
        assert_eq!(web.conditions["job"], "service_completed_successfully");
        // A record from before it was kept.
        let stopped: StoppedContainer = serde_json::from_str(r#"{"id":"i","name":"n"}"#).unwrap();
        assert!(stopped.conditions.is_empty());
    }

    #[test]
    fn a_condition_is_met_will_be_or_will_not() {
        let state = |status, exit_code, health: Option<Health>| ContainerState {
            status: Some(status),
            exit_code: Some(exit_code),
            health: health.map(|status| bollard::models::Health {
                status: Some(status),
                ..Default::default()
            }),
            ..Default::default()
        };
        let running = |health| state(Status::RUNNING, 0, health);
        let healthy = |state: ContainerState| condition_met("service_healthy", &state);
        assert_eq!(healthy(running(Some(Health::STARTING))), None);
        assert_eq!(healthy(running(Some(Health::HEALTHY))), Some(Ok(())));
        assert!(matches!(
            healthy(running(Some(Health::UNHEALTHY))),
            Some(Err(_))
        ));
        assert_eq!(healthy(running(None)), Some(Ok(())));
        assert!(matches!(
            healthy(state(Status::EXITED, 1, Some(Health::STARTING))),
            Some(Err(_))
        ));
        let completed =
            |state: ContainerState| condition_met("service_completed_successfully", &state);
        assert_eq!(completed(running(None)), None);
        assert_eq!(completed(state(Status::EXITED, 0, None)), Some(Ok(())));
        assert!(matches!(
            completed(state(Status::EXITED, 3, None)),
            Some(Err(_))
        ));
        assert_eq!(
            condition_met("service_started", &running(Some(Health::STARTING))),
            Some(Ok(()))
        );

        assert_eq!(why_ended(&running(None)), None);
        assert_eq!(why_ended(&state(Status::EXITED, 0, None)), None);
        for status in [Status::EXITED, Status::RESTARTING, Status::DEAD] {
            assert!(why_ended(&state(status, 7, None)).is_some(), "{status:?}");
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
