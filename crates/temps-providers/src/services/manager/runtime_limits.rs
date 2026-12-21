// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Container runtime inspection, stats, resource limits and log ingestion.

use super::lifecycle::TlsLockHeld;
use crate::externalsvc::{ServiceConfig, ServiceType};
use crate::remote_service_client::{AgentSupport, RemoteServiceClient, ServiceContainerRuntime};
use crate::services::*;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set};
use std::collections::HashMap;
use temps_entities::{external_services, service_members};
use tracing::info;

/// Why a service's container is being recreated, for its messages.
#[derive(Debug, Clone, Copy)]
pub(super) struct ContainerRecreate {
    /// What is applied ("the new shm size"), for refusals.
    pub(super) what: &'static str,
    /// The recreate guard's operation ("applying a new /dev/shm size").
    pub(super) operation: &'static str,
}

impl ContainerRecreate {
    pub(super) const SHM_SIZE: Self = Self {
        what: "the new shm size",
        operation: "applying a new /dev/shm size",
    };
    pub(super) const HEALTHCHECK: Self = Self {
        what: "the new healthcheck",
        operation: "applying new healthcheck settings",
    };
}

/// One container behind a service, and the node whose Docker runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MemberContainer {
    /// `service_members.role` for cluster members; "standalone" otherwise.
    pub(super) role: String,
    pub(super) container_name: String,
    /// The worker that runs it; `None` (or node 0) for the control plane.
    pub(super) node_id: Option<i32>,
}

impl MemberContainer {
    /// The worker whose agent must be asked, or `None` for this host.
    pub(super) fn worker(&self) -> Option<i32> {
        self.node_id
            .filter(|node_id| *node_id != ExternalServiceManager::CONTROL_PLANE_NODE_ID)
    }
}

/// The agent clients a single runtime or stats request uses, one per
/// worker, so a cluster with several members on one node builds one client.
/// A node whose client cannot be built keeps the reason, for every member on
/// it.
#[derive(Default)]
pub(super) struct WorkerClients(HashMap<i32, Result<RemoteServiceClient, String>>);

impl WorkerClients {
    pub(super) async fn get(
        &mut self,
        manager: &ExternalServiceManager,
        node_id: i32,
    ) -> Result<&RemoteServiceClient, String> {
        let entry = match self.0.entry(node_id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let client = manager
                    .get_remote_client(node_id)
                    .await
                    .map_err(|error| format!("cannot reach the agent on node {node_id}: {error}"));
                entry.insert(client)
            }
        };
        match entry {
            Ok(client) => Ok(client),
            Err(reason) => Err(reason.clone()),
        }
    }
}

fn runtime_info(
    member: &MemberContainer,
    runtime: ServiceContainerRuntime,
    unavailable_reason: Option<String>,
) -> ContainerRuntimeInfo {
    let mb = |bytes: Option<i64>| bytes.map(|bytes| bytes / (1024 * 1024));
    ContainerRuntimeInfo {
        role: member.role.clone(),
        container_name: member.container_name.clone(),
        container_id: runtime.container_id,
        status: runtime.status,
        restart_count: runtime.restart_count,
        oom_killed: runtime.oom_killed,
        exit_code: runtime.exit_code,
        started_at: runtime.started_at,
        finished_at: runtime.finished_at,
        image: runtime.image,
        resource_limits: crate::externalsvc::ServiceResourceLimits {
            memory_mb: mb(runtime.memory_bytes),
            memory_swap_mb: mb(runtime.memory_swap_bytes),
            nano_cpus: runtime.nano_cpus,
            cpu_shares: runtime.cpu_shares,
            shm_size_mb: mb(runtime.shm_size_bytes),
        },
        unavailable_reason,
    }
}

fn unavailable_runtime(member: &MemberContainer, reason: String) -> ContainerRuntimeInfo {
    runtime_info(member, ServiceContainerRuntime::default(), Some(reason))
}

pub(super) fn empty_stats(
    member: &MemberContainer,
    unavailable_reason: Option<String>,
) -> ContainerStatsSample {
    ContainerStatsSample {
        role: member.role.clone(),
        container_name: member.container_name.clone(),
        cpu_percent: None,
        memory_usage_bytes: None,
        memory_limit_bytes: None,
        memory_percent: None,
        online_cpus: None,
        unavailable_reason,
    }
}

/// Why a local container cannot be observed on a server without Docker.
pub(super) fn no_local_docker_reason(error: &temps_core::DockerUnavailable) -> String {
    format!("this server has no local Docker daemon to read the container from: {error}")
}

/// What to tell the operator when a worker's agent predates `what`.
pub(super) fn agent_too_old(node: &str, node_id: i32, what: &str) -> String {
    format!(
        "the agent on node {node} (id {node_id}) does not report {what}; update the agent on \
         node {node} to this release"
    )
}

impl ExternalServiceManager {
    /// Every container that makes up this service and the node it runs on.
    /// Standalone services return a single entry; cluster services return
    /// one entry per `service_members` row. Needs no Docker daemon.
    pub(super) async fn resolve_member_containers(
        &self,
        service: &external_services::Model,
    ) -> Result<Vec<MemberContainer>, ExternalServiceError> {
        if service.topology == "cluster" {
            let members = service_members::Entity::find()
                .filter(service_members::Column::ServiceId.eq(service.id))
                .all(self.db.as_ref())
                .await?;
            Ok(members
                .into_iter()
                .map(|m| MemberContainer {
                    role: m.role,
                    container_name: m.container_name,
                    node_id: m.node_id,
                })
                .collect())
        } else {
            let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
                ExternalServiceError::InvalidServiceType {
                    id: service.id,
                    service_type: service.service_type.clone(),
                }
            })?;
            let parameters = self.get_service_parameters(service.id).await?;
            // Every engine knows its own naming convention, and a name
            // recorded in the parameters (an imported container, or the one
            // a worker's agent reported) wins. No engine is built for this,
            // so it works on a control-plane-profile server.
            let container_name = self
                .service_metadata(service.id, &service.name, service_type, &parameters)?
                .container_name();
            Ok(vec![MemberContainer {
                role: "standalone".to_string(),
                container_name,
                node_id: service.node_id,
            }])
        }
    }

    /// Inspect a container on this host's Docker. A missing container is a
    /// soft signal (`container_id: None`) so the UI renders "container
    /// missing" instead of a 500; no daemon, or a failed inspection, says why.
    async fn inspect_local_container(&self, member: &MemberContainer) -> ContainerRuntimeInfo {
        let docker = match self.docker.require() {
            Ok(docker) => docker,
            Err(error) => return unavailable_runtime(member, no_local_docker_reason(&error)),
        };
        match docker
            .inspect_container(
                &member.container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => runtime_info(member, ServiceContainerRuntime::from_inspect(&info), None),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => runtime_info(member, ServiceContainerRuntime::default(), None),
            Err(error) => unavailable_runtime(
                member,
                format!(
                    "failed to inspect container '{}': {error}",
                    member.container_name
                ),
            ),
        }
    }

    /// Ask the agent on `node_id` for a container's runtime state.
    async fn inspect_worker_container(
        &self,
        clients: &mut WorkerClients,
        member: &MemberContainer,
        node_id: i32,
    ) -> ContainerRuntimeInfo {
        let client = match clients.get(self, node_id).await {
            Ok(client) => client,
            Err(reason) => return unavailable_runtime(member, reason),
        };
        match client.service_runtime(&member.container_name).await {
            Ok(AgentSupport::Supported(runtime)) => runtime_info(member, runtime, None),
            Ok(AgentSupport::Unsupported) => unavailable_runtime(
                member,
                agent_too_old(client.node_name(), node_id, "container runtime state"),
            ),
            Err(error) => unavailable_runtime(member, error.to_string()),
        }
    }

    /// Get a snapshot of every container that makes up this service:
    /// status, restart count, OOM-killed flag, exit code, and current
    /// applied resource limits. A container on a worker node is read through
    /// that node's agent; one that cannot be read says why in
    /// `unavailable_reason`.
    pub async fn get_service_runtime(
        &self,
        service_id: i32,
    ) -> Result<ServiceRuntimeReport, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        let containers = self.resolve_member_containers(&service).await?;

        let mut clients = WorkerClients::default();
        let mut members = Vec::with_capacity(containers.len());
        for member in &containers {
            members.push(match member.worker() {
                Some(node_id) => {
                    self.inspect_worker_container(&mut clients, member, node_id)
                        .await
                }
                None => self.inspect_local_container(member).await,
            });
        }

        Ok(ServiceRuntimeReport {
            service_id: service.id,
            topology: service.topology,
            members,
        })
    }

    /// Take `samples` one-shot stats samples of a member container, oldest
    /// first: from this host's Docker, or through the agent of the worker
    /// that runs it. `Err` carries why nothing could be sampled.
    pub(super) async fn sample_member(
        &self,
        clients: &mut WorkerClients,
        member: &MemberContainer,
        samples: usize,
    ) -> Result<Vec<bollard::models::ContainerStatsResponse>, String> {
        let stats = match member.worker() {
            Some(node_id) => {
                let client = clients.get(self, node_id).await?;
                match client.service_stats(&member.container_name, samples).await {
                    Ok(AgentSupport::Supported(stats)) => stats,
                    Ok(AgentSupport::Unsupported) => {
                        return Err(format!(
                            "stats unavailable: {}",
                            agent_too_old(client.node_name(), node_id, "resource usage")
                        ))
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
            None => {
                let docker = self
                    .docker
                    .require()
                    .map_err(|error| no_local_docker_reason(&error))?;
                temps_service_protocol::sample_container_stats(
                    &docker,
                    &member.container_name,
                    samples,
                )
                .await
                .map_err(|error| {
                    format!(
                        "failed to sample container '{}': {error}",
                        member.container_name
                    )
                })?
            }
        };
        Ok(stats.samples)
    }

    /// Sample CPU and memory from every container in this service. Docker's
    /// `one_shot` response zeroes `precpu_stats`, so each container is
    /// sampled twice a second apart and the CPU percentage is the delta
    /// between them, as `docker stats` computes it. A container on a worker
    /// is sampled by that node's agent and computed here with the same
    /// formula; one that cannot be sampled says why in `unavailable_reason`.
    pub async fn get_service_stats(
        &self,
        service_id: i32,
    ) -> Result<ServiceStatsReport, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        let containers = self.resolve_member_containers(&service).await?;

        let mut clients = WorkerClients::default();
        let mut members = Vec::with_capacity(containers.len());
        for member in &containers {
            let sample = match self
                .sample_member(
                    &mut clients,
                    member,
                    temps_service_protocol::MAX_SERVICE_STATS_SAMPLES,
                )
                .await
            {
                // `compute_stats_sample` takes (current = later, previous =
                // earlier); reversed, the CPU delta is negative and reads
                // as `None`.
                Ok(samples) => match samples.as_slice() {
                    [first, second, ..] => compute_stats_sample(
                        member.role.clone(),
                        member.container_name.clone(),
                        second,
                        first.cpu_stats.as_ref(),
                    ),
                    [only] => compute_stats_sample(
                        member.role.clone(),
                        member.container_name.clone(),
                        only,
                        None,
                    ),
                    // Missing or stopped container.
                    [] => empty_stats(member, None),
                },
                Err(reason) => empty_stats(member, Some(reason)),
            };
            members.push(sample);
        }

        Ok(ServiceStatsReport {
            service_id: service.id,
            topology: service.topology,
            members,
        })
    }

    /// Apply a resource-limits block to every container that backs this
    /// service via Docker's live `update_container` API. Works on running
    /// AND stopped containers (Docker accepts updates for both states —
    /// stopped containers pick up the new caps on next start).
    ///
    /// **Limitation: removing a previously-set memory cap requires a
    /// container recreate on most Docker setups.** The Docker daemon
    /// silently treats `Memory: 0` as "no change" and rejects `Memory:
    /// -1` with "Minimum memory limit allowed is 6MB" on Docker Desktop /
    /// recent versions. We detect this case and mark the outcome as
    /// "requires_recreate" so the UI can prompt the operator to restart.
    ///
    /// CPU caps don't have this problem: `NanoCpus: 0` correctly removes
    /// the CPU cap on a running container.
    ///
    /// Returns a per-member outcome so the caller can tell which
    /// containers got the update and which were skipped (missing or
    /// errored). Never fails the request as a whole — limits are already
    /// persisted in the DB by the time this runs.
    async fn apply_limits_to_running_containers(
        &self,
        service: &external_services::Model,
        limits: &crate::externalsvc::ServiceResourceLimits,
    ) -> Vec<ResourceLimitApplyResult> {
        // Resolve every container name that backs this service. Soft-fails
        // back to an empty list when resolution itself errors so the
        // outer call doesn't blow up — limits are already persisted.
        let containers = match self.resolve_member_containers(service).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    service_id = service.id,
                    error = %e,
                    "Could not resolve member containers for live limit update"
                );
                return Vec::new();
            }
        };

        let mut results = Vec::with_capacity(containers.len());

        let docker = self.docker.get();
        for member in containers {
            let MemberContainer {
                role,
                container_name,
                ..
            } = member.clone();
            // This host's Docker cannot update a worker's container, and
            // "missing" would be wrong: it exists there.
            if let Some(node_id) = member.worker() {
                results.push(ResourceLimitApplyResult {
                    role,
                    container_name,
                    outcome: "failed".to_string(),
                    error: Some(format!(
                        "the container runs on worker node {node_id}, which this server cannot \
                         update live yet; the new caps are stored but not applied to the \
                         running container"
                    )),
                });
                continue;
            }
            let Some(docker) = docker else {
                results.push(ResourceLimitApplyResult {
                    role,
                    container_name,
                    outcome: "failed".to_string(),
                    error: Some(
                        "this server has no local Docker daemon to update the container with; \
                         the new caps are stored but not applied to the running container"
                            .to_string(),
                    ),
                });
                continue;
            };
            // First check whether the container actually exists. Calling
            // update_container on a missing name returns a confusing 404;
            // distinguishing "missing" from "failed" up front gives the
            // operator a clearer signal in the response.
            let inspected = docker
                .inspect_container(
                    &container_name,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await;

            let outcome = match inspected {
                Err(_) => ResourceLimitApplyResult {
                    role,
                    container_name,
                    outcome: "missing".to_string(),
                    error: None,
                },
                Ok(info) => {
                    let is_running = info.state.as_ref().and_then(|s| s.running).unwrap_or(false);

                    // Detect "removing a previously-set memory cap" up
                    // front: if the container currently has a non-zero
                    // memory limit and the new request is unlimited, the
                    // live update can't honor it. Tell the caller they
                    // need to restart the container to pick up the
                    // change. The persisted limits are correct, and the
                    // recreate path in the engines' `start()` will apply
                    // them on next boot.
                    let current_memory = info
                        .host_config
                        .as_ref()
                        .and_then(|hc| hc.memory)
                        .unwrap_or(0);
                    let removing_memory_cap = current_memory > 0 && limits.memory_mb.is_none();

                    // Detect a shared-memory (`/dev/shm`) size change. Docker
                    // cannot hot-apply `shm_size` — it's a create-time-only
                    // HostConfig field with no slot in the update API — so a
                    // changed shm requires removing + recreating the
                    // container. Only flag when the operator explicitly set a
                    // size that differs from what the live container has; an
                    // unset (None) shm leaves whatever Docker already chose and
                    // must not trigger a spurious recreate against the 64 MiB
                    // default.
                    let current_shm = info
                        .host_config
                        .as_ref()
                        .and_then(|hc| hc.shm_size)
                        .unwrap_or(0);
                    let shm_changed = match limits.shm_size_mb {
                        Some(mb) => {
                            current_shm > 0 && mb.saturating_mul(1024 * 1024) != current_shm
                        }
                        None => false,
                    };

                    if removing_memory_cap {
                        ResourceLimitApplyResult {
                            role,
                            container_name,
                            outcome: "requires_recreate".to_string(),
                            error: Some(
                                "Docker cannot remove a memory limit on a live \
                                 container. Restart the service to apply unlimited \
                                 memory."
                                    .to_string(),
                            ),
                        }
                    } else if shm_changed {
                        ResourceLimitApplyResult {
                            role,
                            container_name,
                            outcome: "requires_recreate".to_string(),
                            error: Some(
                                "Changing shared-memory (/dev/shm) size requires \
                                 deleting and recreating the container (a stop/start \
                                 reuses the old container and keeps the old shm size). \
                                 Recreate the service to apply the new shm size."
                                    .to_string(),
                            ),
                        }
                    } else {
                        // Build the body fresh per-container so a future
                        // per-member override (different caps per cluster
                        // role, etc.) slots in cleanly.
                        let body = build_container_update_body(limits);
                        match docker.update_container(&container_name, body).await {
                            Ok(()) => {
                                // The health monitor caches each container's
                                // CPU limit: make it read this one on its next
                                // tick. Done per member, before the next await,
                                // so a caller dropped mid-loop cannot leave an
                                // applied cap behind a stale cached one.
                                self.note_cpu_limits_changed();
                                ResourceLimitApplyResult {
                                    role,
                                    container_name,
                                    outcome: if is_running { "applied" } else { "stopped" }
                                        .to_string(),
                                    error: None,
                                }
                            }
                            Err(e) => {
                                // Most common failure: setting memory
                                // below current usage (Docker rejects).
                                // Surface the raw message so the operator
                                // sees the actionable detail.
                                let msg = e.to_string();
                                tracing::warn!(
                                    service_id = service.id,
                                    container = %container_name,
                                    error = %msg,
                                    "docker update_container rejected"
                                );
                                ResourceLimitApplyResult {
                                    role,
                                    container_name,
                                    outcome: "failed".to_string(),
                                    error: Some(msg),
                                }
                            }
                        }
                    }
                }
            };
            results.push(outcome);
        }

        results
    }

    /// Persist a new resource-limits block onto an existing service's
    /// `external_service_params`, then live-apply via Docker's update API.
    ///
    /// Memory and CPU caps can be hot-changed on running containers — no
    /// restart required. Stopped containers also accept the update; they
    /// pick up the new caps on next start. When the container is
    /// completely absent (e.g., never created on this node), only the
    /// stored config is updated and the apply step records "missing".
    /// Delete and recreate a service's container so a new `/dev/shm` size
    /// takes effect.
    ///
    /// `shm_size` is fixed when a Docker container is created — there is no
    /// live update for it, and a plain stop+start reuses the existing
    /// container (keeping the old shm). The only way to apply a new value is
    /// to REMOVE the container and let the engine recreate it. We remove the
    /// container with `v: false` so the **data volume is preserved** (the
    /// engine's `remove()` trait method would also drop the volume — we must
    /// not use it here), then call `initialize_service`, whose
    /// `create_container` now takes the create branch and bakes in the new
    /// `HostConfig.shm_size`.
    ///
    /// Scope: standalone, local-node services. Remote-node and cluster
    /// services are rejected with a clear message so the caller surfaces
    /// "recreate manually" rather than silently doing nothing.
    async fn recreate_service_container_for_shm(
        &self,
        service: &external_services::Model,
        held: &TlsLockHeld<'_>,
    ) -> Result<(), ExternalServiceError> {
        Self::recreate_supported_here(service, ContainerRecreate::SHM_SIZE)?;
        self.recreate_service_container_holding(service, ContainerRecreate::SHM_SIZE, held)
            .await
    }

    /// Apply a shared-memory size saved while `service` was not running,
    /// before it starts: when its existing container (`container_name`) was
    /// created with another /dev/shm size than the stored limits ask for, it
    /// is recreated through the recreate guard, which starts the new one and
    /// records the service as started. Returns whether it was recreated; when
    /// not, the caller starts the container as usual.
    ///
    /// Nothing is done for an imported container (its mounts are not Temps'
    /// to recreate), one on a worker or of a cluster, or a container that does
    /// not exist (it is created with the stored size). An unset size is
    /// Docker's default. A
    /// refusal leaves the container untouched, so the start goes on with the
    /// old size and the reason is logged; any other recreate failure ends the
    /// start with the guard's account.
    pub(super) async fn apply_saved_shm_before_start(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        container_name: &str,
        held: &TlsLockHeld<'_>,
    ) -> Result<bool, ExternalServiceError> {
        if parameters.contains_key("container_name")
            || Self::recreate_supported_here(service, ContainerRecreate::SHM_SIZE).is_err()
        {
            return Ok(false);
        }
        // An unset size is Docker's default: a size cleared while the service
        // was not running is undone too.
        let desired = crate::externalsvc::ServiceResourceLimits::from_parameters(
            &serde_json::json!({ "resources": parameters.get("resources") }),
        )
        .shm_size_mb;
        let docker = self.docker.require()?;
        let live = match docker
            .inspect_container(
                container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info.host_config.and_then(|hc| hc.shm_size),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(false),
            Err(e) => {
                return Err(ExternalServiceError::DockerError {
                    id: service.id,
                    reason: format!(
                        "Failed to inspect container '{}' of service '{}' for its shared memory size before starting it: {}",
                        container_name, service.name, e
                    ),
                })
            }
        };
        if !shm_differs(desired, live) {
            return Ok(false);
        }
        info!(
            service_id = service.id,
            container = %container_name,
            "Applying the shared memory size saved while the service was not running"
        );
        match self
            .recreate_service_container_holding(service, ContainerRecreate::SHM_SIZE, held)
            .await
        {
            Ok(()) => Ok(true),
            Err(error @ ExternalServiceError::DataSafetyRefusal { .. }) => {
                tracing::warn!(
                    service_id = service.id,
                    error = %error,
                    "The saved shared memory size was not applied; starting the existing container with its old size"
                );
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Delete and recreate a standalone, control-plane service's container
    /// through the recreate guard, keeping its volumes and configuration, so
    /// a create-time-only setting (`what`) takes effect. See
    /// [`Self::recreate_service_container_for_shm`] for the steps.
    ///
    /// `still_applies` is checked on the service as it is once the service's
    /// lock is held, so a start or stop that finished meanwhile is seen (both
    /// take the lock) and nothing changes it until the recreate is done.
    #[cfg(test)]
    pub(super) async fn recreate_service_container_preserving_data(
        &self,
        service: &external_services::Model,
        purpose: ContainerRecreate,
        still_applies: impl FnOnce(&external_services::Model) -> Result<(), ExternalServiceError>,
    ) -> Result<(), ExternalServiceError> {
        let always = || async { Ok::<(), std::convert::Infallible>(()) };
        match self
            .recreate_service_container_preserving_data_if(service, purpose, always, still_applies)
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// [`Self::recreate_service_container_preserving_data`] for a caller
    /// whose permission must still hold once the service's lock is taken:
    /// `still_allowed` runs first once the lock is held, before anything is
    /// read or recreated. Its error is returned as is, outside the
    /// recreate's own result.
    pub(super) async fn recreate_service_container_preserving_data_if<E, Fut>(
        &self,
        service: &external_services::Model,
        purpose: ContainerRecreate,
        still_allowed: impl FnOnce() -> Fut,
        still_applies: impl FnOnce(&external_services::Model) -> Result<(), ExternalServiceError>,
    ) -> Result<Result<(), ExternalServiceError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        if let Err(error) = Self::recreate_supported_here(service, purpose) {
            return Ok(Err(error));
        }

        // The TLS lock before the container's: a TLS mode change takes them
        // in that order, and the recreate reads the TLS mode (ADR 093).
        let tls_lock = self.service_tls_locks.for_service(service.id).await;
        let held = tls_lock.lock().await;
        still_allowed().await?;
        let current = match self.get_service(service.id).await {
            Ok(current) => current,
            Err(error) => return Ok(Err(error)),
        };
        if let Err(error) = still_applies(&current) {
            return Ok(Err(error));
        }
        Ok(self
            .recreate_service_container_holding(service, purpose, &held)
            .await)
    }

    /// Refuse a recreate this control plane cannot do for `service`: on a
    /// remote node or of a cluster.
    fn recreate_supported_here(
        service: &external_services::Model,
        purpose: ContainerRecreate,
    ) -> Result<(), ExternalServiceError> {
        // Remote-node containers live on a worker's Docker daemon, not on
        // `self.docker`. Removing here would target the wrong daemon. The
        // worker's create path already honors shm; the operator must
        // redeploy/recreate the service on that node.
        if service.node_id.is_some() {
            return Err(ExternalServiceError::InternalError {
                reason: format!(
                    "Service {} runs on a remote node; recreate it on that node to apply {}",
                    service.id, purpose.what
                ),
            });
        }

        // Cluster recreate spans multiple members with ordering constraints
        // (monitor → primary → replicas) and isn't covered by
        // `initialize_service`. Don't pretend; tell the operator to recreate.
        if service.topology == "cluster" {
            return Err(ExternalServiceError::InternalError {
                reason: format!(
                    "Service {} is a cluster; recreate its members to apply {}",
                    service.id, purpose.what
                ),
            });
        }
        Ok(())
    }

    /// [`Self::recreate_service_container_preserving_data`] for a caller that
    /// already holds the service's lock and checked the recreate applies.
    async fn recreate_service_container_holding(
        &self,
        service: &external_services::Model,
        purpose: ContainerRecreate,
        held: &TlsLockHeld<'_>,
    ) -> Result<(), ExternalServiceError> {
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service.id).await?;
        let instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            &parameters,
        )?;
        let container_name = instance.get_docker_container_name();

        // Recreating a local container needs a real Docker daemon; this is
        // a hard requirement (the caller already ruled out remote/cluster).
        let docker = self.docker.require()?;

        // Through the shared guard (#1415): refuse unless the new container
        // mounts the data the current one uses, keep the current one until
        // the new one is verified to hold the same data, restore it otherwise.
        let service_config = ServiceConfig {
            name: service.name.clone(),
            service_type: ServiceType::from_str(&service.service_type).map_err(|_| {
                ExternalServiceError::InvalidServiceType {
                    id: service.id,
                    service_type: service.service_type.clone(),
                }
            })?,
            version: service.version.clone(),
            parameters: serde_json::to_value(&parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to serialize parameters of service {}: {}",
                        service.id, e
                    ),
                }
            })?,
        };
        let (engine, replacement) = instance.recreate_plan(&service_config).ok_or_else(|| {
            ExternalServiceError::DataSafetyRefusal {
                service_id: service.id,
                name: service.name.clone(),
                reason: format!(
                    "its {} container '{}' cannot be recreated safely by Temps (imported, or an engine without a known storage layout), so {} was saved but not applied. Recreate the container by hand with the same mounts",
                    service.service_type, container_name, purpose.what
                ),
            }
        })?;
        let report = crate::externalsvc::recreate_guard::recreate_preserving_data(
            crate::externalsvc::recreate_guard::RecreateRequest {
                docker: docker.as_ref(),
                engine,
                service_name: &service.name,
                container_name: &container_name,
                replacement,
                operation: purpose.operation,
            },
            || self.initialize_service_holding(service.id, held),
        )
        .await;
        let report = match report {
            Ok(report) => report,
            Err(error) => {
                self.record_state_after_recreate(service, &container_name, &error)
                    .await;
                return Err(recreate_failure(service, error));
            }
        };
        info!(
            service_id = service.id,
            container = %container_name,
            replaced = report.replaced,
            operation = purpose.operation,
            "Recreated container; data verified"
        );
        Ok(())
    }

    /// Record the state a failed guarded recreate left `service` in. The
    /// create step ran inside the guard and recorded nothing
    /// ([`crate::externalsvc::recreate_guard::recreating`]); the guard has
    /// put the original back since, so its state is read now:
    ///
    /// - a refusal, or an inspection that failed before anything was
    ///   changed, leaves the service as it was, so nothing is recorded;
    /// - with the original verified back in place, the service is
    ///   `running` or `stopped` as that container is;
    /// - otherwise the original may still be set aside, or a replacement
    ///   may hold its name, and the service is recorded `failed` (#2555
    ///   review).
    async fn record_state_after_recreate(
        &self,
        service: &external_services::Model,
        container_name: &str,
        error: &crate::externalsvc::recreate_guard::RecreateGuardError,
    ) {
        // Nothing was changed: an inspection that failed in the preflight
        // (Docker unreachable) says nothing about the service, which still
        // runs as recorded (#2555 review).
        if error.changed_nothing() {
            return;
        }
        if !error.original_in_place() {
            self.record_state(
                service.id,
                "failed",
                &format!(
                    "recreating its container '{container_name}' failed and the original was \
                     not confirmed back in place: {error}"
                ),
            )
            .await;
            return;
        }
        let running = match self.require_docker() {
            Ok(docker) => docker
                .inspect_container(
                    container_name,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .map(|info| info.state.and_then(|state| state.running).unwrap_or(false))
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match running {
            Ok(true) => {
                let written = external_services::Entity::update_many()
                    .col_expr(
                        external_services::Column::Status,
                        sea_orm::sea_query::Expr::value("running"),
                    )
                    .col_expr(
                        external_services::Column::ErrorMessage,
                        sea_orm::sea_query::Expr::value(None::<String>),
                    )
                    .col_expr(
                        external_services::Column::UpdatedAt,
                        sea_orm::sea_query::Expr::value(Utc::now()),
                    )
                    .filter(external_services::Column::Id.eq(service.id))
                    .exec(self.db.as_ref())
                    .await;
                if let Err(db_error) = written {
                    tracing::error!(
                        service_id = service.id,
                        error = %db_error,
                        "Could not record service {} running after its original container was \
                         restored",
                        service.id
                    );
                }
            }
            Ok(false) => {
                self.record_state(
                    service.id,
                    "stopped",
                    &format!(
                        "recreating its container '{container_name}' failed; the original was put \
                         back and is not running"
                    ),
                )
                .await;
            }
            Err(reason) => {
                self.record_state(
                    service.id,
                    "failed",
                    &format!(
                        "recreating its container '{container_name}' failed, and the restored \
                         original could not be read ({reason})"
                    ),
                )
                .await;
            }
        }
    }

    /// Whether Temps can recreate `service`'s container from `parameters`:
    /// its engine has a recreate plan for them. A start applies a saved
    /// create-time setting only then
    /// ([`Self::apply_saved_shm_before_start`] refuses otherwise).
    fn engine_recreates_container(
        &self,
        service: &external_services::Model,
        parameters: &serde_json::Value,
    ) -> bool {
        let Ok(service_type) = ServiceType::from_str(&service.service_type) else {
            return false;
        };
        let Ok(instance) = self.create_service_instance_for_parameter_value(
            service.name.clone(),
            service_type,
            parameters,
        ) else {
            return false;
        };
        instance
            .recreate_plan(&ServiceConfig {
                name: service.name.clone(),
                service_type,
                version: service.version.clone(),
                parameters: parameters.clone(),
            })
            .is_some()
    }

    /// This service's log ingestion override (both `None` = inherit).
    pub async fn get_log_ingestion(
        &self,
        service_id: i32,
    ) -> Result<ServiceLogIngestion, ExternalServiceError> {
        Ok(ServiceLogIngestion::of(
            &self.get_service(service_id).await?,
        ))
    }

    /// Replace this service's log ingestion override. Takes effect on its
    /// running containers within a minute (the log aggregator's budget sync)
    /// without recreating anything.
    pub async fn set_log_ingestion(
        &self,
        service_id: i32,
        settings: ServiceLogIngestion,
    ) -> Result<ServiceLogIngestionUpdate, ExternalServiceError> {
        temps_config::ContainerLogSettings::validate_ingest_override(
            settings.log_ingest_lines_per_sec,
            settings.log_ingest_kib_per_sec,
        )
        .map_err(|reason| ExternalServiceError::ParameterValidationFailed { service_id, reason })?;

        const OPERATION: &str = "saving the log ingestion budget of";
        let txn = begin_bounded_transaction(&self.db, service_id, OPERATION, SERVICE_LOCK_TIMEOUT)
            .await?;
        let (previous, service_name) =
            match Self::write_log_ingestion(&txn, service_id, &settings).await {
                Ok(saved) => saved,
                Err(error) => {
                    // Roll back now so the row lock is not held until the
                    // pooled connection is recycled.
                    let error = lock_timeout_or_database_error(
                        service_id,
                        OPERATION,
                        SERVICE_LOCK_TIMEOUT,
                        error,
                    );
                    return Err(rollback_before_error(txn, error).await);
                }
            };
        txn.commit().await?;

        info!(
            service_id,
            lines_per_sec = ?settings.log_ingest_lines_per_sec,
            kib_per_sec = ?settings.log_ingest_kib_per_sec,
            "log ingestion override saved for external service {} ({})",
            service_id,
            service_name
        );
        Ok(ServiceLogIngestionUpdate {
            service_id,
            service_name,
            previous,
            current: settings,
        })
    }

    /// The locked read-compare-write behind [`Self::set_log_ingestion`].
    /// Returns the previous override and the service name.
    async fn write_log_ingestion(
        txn: &sea_orm::DatabaseTransaction,
        service_id: i32,
        settings: &ServiceLogIngestion,
    ) -> Result<(ServiceLogIngestion, String), ExternalServiceError> {
        let service = external_services::Entity::find_by_id(service_id)
            .lock_exclusive()
            .one(txn)
            .await?
            .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
        let previous = ServiceLogIngestion::of(&service);
        let service_name = service.name.clone();
        if previous != *settings {
            let mut active: external_services::ActiveModel = service.into();
            active.log_ingest_lines_per_sec = Set(settings.log_ingest_lines_per_sec);
            active.log_ingest_kib_per_sec = Set(settings.log_ingest_kib_per_sec);
            active.updated_at = Set(Utc::now());
            active.update(txn).await?;
        }
        Ok((previous, service_name))
    }

    pub async fn update_service_resource_limits(
        &self,
        service_id: i32,
        new_limits: crate::externalsvc::ServiceResourceLimits,
    ) -> Result<ResourceLimitsUpdateResponse, ExternalServiceError> {
        let always = || async { Ok::<(), std::convert::Infallible>(()) };
        match self
            .update_service_resource_limits_if(service_id, new_limits, always)
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// [`Self::update_service_resource_limits`] for a caller whose permission
    /// must still hold once the service's lock is taken, as for
    /// [`Self::update_service_if`]: the change waits for any update, upgrade
    /// or start of the service, and `still_allowed` runs after it got the
    /// lock and before anything is read, saved or applied, so a caller whose
    /// access was revoked while waiting (an unlinked project, a revoked key)
    /// changes nothing and no container is replaced. Its error is returned
    /// as is, outside the update's own result.
    pub async fn update_service_resource_limits_if<E, Fut>(
        &self,
        service_id: i32,
        new_limits: crate::externalsvc::ServiceResourceLimits,
        still_allowed: impl FnOnce() -> Fut,
    ) -> Result<Result<ResourceLimitsUpdateResponse, ExternalServiceError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        if let Err(e) = new_limits.validate() {
            return Ok(Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: e,
            }));
        }

        // Held from the first read to the live apply: an update, upgrade or
        // start of the service replaces its stored configuration and its
        // container, so one running meanwhile would overwrite the limits
        // saved here, or apply them to a container it then replaces.
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        still_allowed().await?;
        Ok(self
            .update_service_resource_limits_holding(service_id, new_limits, &held)
            .await)
    }

    async fn update_service_resource_limits_holding(
        &self,
        service_id: i32,
        new_limits: crate::externalsvc::ServiceResourceLimits,
        held: &TlsLockHeld<'_>,
    ) -> Result<ResourceLimitsUpdateResponse, ExternalServiceError> {
        // Refused before anything is saved, as for an update.
        self.ensure_no_active_upgrade(service_id).await?;

        // Load the service plus its current parameters JSON.
        let service = self.get_service(service_id).await?;
        let mut config_json: serde_json::Value = match service.config.as_deref() {
            Some(s) => match self.encryption_service.decrypt_string(s) {
                Ok(decrypted) => serde_json::from_str(&decrypted).map_err(|e| {
                    ExternalServiceError::InternalError {
                        reason: format!(
                            "Failed to parse stored config for service {}: {}",
                            service_id, e
                        ),
                    }
                })?,
                Err(e) => {
                    return Err(ExternalServiceError::InternalError {
                        reason: format!(
                            "Failed to decrypt config for service {}: {}",
                            service_id, e
                        ),
                    })
                }
            },
            None => serde_json::json!({}),
        };

        // Capture the prior shm size before we splice in the new block.
        // shm_size is create-time-only in Docker, so a change here means the
        // container must be removed + recreated — a plain live update can't
        // honor it. We compare prior vs new and drive a recreate below.
        let prior_limits = crate::externalsvc::ServiceResourceLimits::from_parameters(&config_json);
        let shm_changed = prior_limits.shm_size_mb != new_limits.shm_size_mb;

        // Splice the resources block into the parameters JSON. Setting
        // `unlimited` removes the block so the service goes back to
        // running without caps.
        if new_limits.is_unlimited() {
            if let Some(obj) = config_json.as_object_mut() {
                obj.remove("resources");
            }
        } else {
            let limits_value = serde_json::to_value(&new_limits).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize resource limits: {}", e),
                }
            })?;
            match config_json.as_object_mut() {
                Some(obj) => {
                    obj.insert("resources".to_string(), limits_value);
                }
                None => {
                    config_json = serde_json::json!({ "resources": limits_value });
                }
            }
        }

        // Re-encrypt and persist.
        let serialized = serde_json::to_string(&config_json).map_err(|e| {
            ExternalServiceError::InternalError {
                reason: format!("Failed to serialize updated config: {}", e),
            }
        })?;
        let encrypted = self
            .encryption_service
            .encrypt_string(&serialized)
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!("Failed to encrypt updated config: {}", e),
            })?;

        let mut active: external_services::ActiveModel = service.clone().into();
        active.config = Set(Some(encrypted));
        self.persist_service_config(service_id, active).await?;

        // When the shared-memory size changed, a live `update_container` can't
        // honor it (shm_size is fixed at container-CREATE time in Docker). The
        // container must be DELETED and recreated — a stop+start reuses the old
        // container and keeps the old shm. `recreate_service_container_for_shm`
        // removes the container (data volume preserved) so the engine's
        // `create_container` rebuilds it with the new `HostConfig.shm_size`.
        //
        // Best-effort: the limits are already persisted, so a recreate failure
        // must not roll them back. We log and fall through to report the
        // per-member outcome — the operator can recreate manually.
        //
        // Only a running service is recreated. A recreate starts the new
        // container, so a stopped service (including one whose edit waited
        // behind a stop for the service's lock, and reads the row as it is
        // now) keeps the saved size until it next starts, where
        // `apply_saved_shm_before_start` applies it.
        let mut shm_not_applied = None;
        if shm_changed && !shm_change_recreates_now(&service) {
            let imported = config_json
                .get("container_name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| !name.trim().is_empty());
            let recreatable = self.engine_recreates_container(&service, &config_json);
            shm_not_applied = Some(shm_saved_for_next_start(&service, imported, recreatable));
        } else if shm_changed {
            if let Err(e) = self
                .recreate_service_container_for_shm(&service, held)
                .await
            {
                shm_not_applied = Some(e.to_string());
                tracing::warn!(
                    service_id,
                    error = %e,
                    "Failed to recreate service container after shm size change; \
                     limits are persisted but the running container still has the \
                     old shm size — recreate manually to apply"
                );
            }
        }

        // Best-effort live apply. Errors here don't undo the persisted
        // limits — the operator can still recreate the container manually
        // to pick them up. After a recreate above, the fresh container
        // already has the new caps, so this reports "applied"/"missing"
        // harmlessly.
        let applied = self
            .apply_limits_to_running_containers(&service, &new_limits)
            .await;

        Ok(ResourceLimitsUpdateResponse {
            limits: new_limits,
            applied,
            shm_not_applied,
        })
    }
}

/// Whether a shared-memory size edit of `service` recreates its container
/// now. A recreate starts the new container, so only a running service is
/// recreated; any other keeps the saved size for its next start.
fn shm_change_recreates_now(service: &external_services::Model) -> bool {
    service.status == "running"
}

/// The `shm_not_applied` of an edit that saved a new shared-memory size of a
/// service that is not running. Only a standalone service Temps created on
/// this node has its container recreated at its next start
/// ([`ExternalServiceManager::apply_saved_shm_before_start`]); a start of a
/// worker's, a cluster's or an imported service reuses its container, which
/// keeps the size it was created with, so those are told how to apply it
/// (#2555 review).
///
/// The same holds for an engine Temps cannot recreate (no
/// [`crate::externalsvc::ExternalService::recreate_plan`], as for Garage):
/// its next start refuses the recreate and reuses the container
/// (`recreatable` false).
fn shm_saved_for_next_start(
    service: &external_services::Model,
    imported: bool,
    recreatable: bool,
) -> String {
    let how = if service.node_id.is_some() {
        "starting it reuses its container on its worker node, which keeps the old size: recreate the service on that node to apply it"
    } else if service.topology == "cluster" {
        "starting it reuses its members' containers, which keep the old size: recreate its members to apply it"
    } else if imported {
        "its container was imported and is managed outside Temps, and starting it reuses that container, which keeps the old size: recreate the container with the new size to apply it"
    } else if !recreatable {
        return format!(
            "service '{}' is {}: its new shared memory size was saved, but its {} container cannot be recreated safely by Temps (an engine without a known storage layout), and starting it reuses that container, which keeps the old size: recreate the container by hand with the same mounts to apply it; its container was not recreated or started",
            service.name, service.status, service.service_type
        );
    } else {
        return format!(
            "service '{}' is {}: its new shared memory size was saved and applies when it next starts; its container was not recreated or started",
            service.name, service.status
        );
    };
    format!(
        "service '{}' is {}: its new shared memory size was saved, but {how}; its container was not recreated or started",
        service.name, service.status
    )
}

/// The /dev/shm size Docker gives a container created without one.
const DOCKER_DEFAULT_SHM_BYTES: i64 = 64 * 1024 * 1024;

/// Whether a container created with `live_bytes` of /dev/shm (Docker's
/// `HostConfig.shm_size`, `None` or 0 when unknown) differs from the
/// `desired_mb` the service's stored limits ask for. An unset size is
/// Docker's default, so a size that was cleared while the service was not
/// running is undone on its next start (#2555 review). An unknown live size
/// never differs.
pub(super) fn shm_differs(desired_mb: Option<i64>, live_bytes: Option<i64>) -> bool {
    let desired = desired_mb.map_or(DOCKER_DEFAULT_SHM_BYTES, |mb| {
        mb.saturating_mul(1024 * 1024)
    });
    matches!(live_bytes, Some(live) if live > 0 && live != desired)
}

/// The error of a guarded recreate of `service`'s container (a shared-memory
/// change, a TLS change). Its text reaches the `shm_not_applied` of a
/// resource update's response and the server log, so it is the guard's own
/// account, which never quotes a failed replacement's output
/// ([`crate::externalsvc::recreate_guard::ReplacementCause`]).
fn recreate_failure(
    service: &external_services::Model,
    error: crate::externalsvc::recreate_guard::RecreateGuardError,
) -> ExternalServiceError {
    if error.is_refusal() {
        ExternalServiceError::DataSafetyRefusal {
            service_id: service.id,
            name: service.name.clone(),
            reason: error.to_string(),
        }
    } else {
        ExternalServiceError::InternalError {
            reason: error.to_string(),
        }
    }
}

/// Map our `ServiceResourceLimits` onto a bollard `ContainerUpdateBody`.
///
/// CRITICAL: Docker uses `0` (not `null`) as the special value for
/// "remove this constraint". Sending `null` leaves the existing limit in
/// place — exactly the bug an operator hits when they switch a service
/// from limited back to unlimited. So we always emit explicit zeros for
/// the four fields we manage.
///
/// Conversions:
/// - memory_mb       → memory       (bytes; 0 = unlimited)
/// - memory_swap_mb  → memory_swap  (bytes; -1 = unlimited swap, 0 = no swap; we map None→0)
/// - nano_cpus       → nano_cpus    (1e9 = 1 core; 0 = unlimited)
/// - cpu_shares      → cpu_shares   (default 1024; 0 = default)
///
/// NOTE: `shm_size` is intentionally absent. Docker treats `/dev/shm` size
/// as create-time-only; `ContainerUpdateBody` has no `shm_size` field.
/// Changing shm requires REMOVING + RECREATING the container — handled by
/// the auto-recreate path in `update_service_resource_limits`, NOT here.
fn build_container_update_body(
    limits: &crate::externalsvc::ServiceResourceLimits,
) -> bollard::models::ContainerUpdateBody {
    let memory_bytes = limits
        .memory_mb
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or(0);
    let memory_swap_bytes = limits
        .memory_swap_mb
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or(0);
    bollard::models::ContainerUpdateBody {
        memory: Some(memory_bytes),
        memory_swap: Some(memory_swap_bytes),
        nano_cpus: Some(limits.nano_cpus.unwrap_or(0)),
        cpu_shares: Some(limits.cpu_shares.unwrap_or(0)),
        ..Default::default()
    }
}

/// Compute the docker-CLI-equivalent CPU percent from two consecutive
/// stats samples. Returns `None` when either sample is missing the
/// counters we need, the deltas are zero/negative (container just
/// started / stopped), or the result isn't finite.
///
/// Formula (matches `docker stats`):
/// ```text
/// cpu_delta    = current.total_usage     - previous.total_usage
/// system_delta = current.system_cpu_usage - previous.system_cpu_usage
/// percent      = (cpu_delta / system_delta) * online_cpus * 100
/// ```
fn cpu_percent_from_delta(
    current: &bollard::models::ContainerCpuStats,
    previous: &bollard::models::ContainerCpuStats,
) -> Option<f64> {
    let cur_total = current.cpu_usage.as_ref()?.total_usage? as i128;
    let prev_total = previous.cpu_usage.as_ref()?.total_usage? as i128;
    let cur_system = current.system_cpu_usage? as i128;
    let prev_system = previous.system_cpu_usage? as i128;

    let cpu_delta = cur_total - prev_total;
    let system_delta = cur_system - prev_system;

    // The system delta is the increment of CPU time available across ALL
    // cores; multiplying by online_cpus rescales the ratio so a fully
    // pinned 4-core container reads as 400%, not 100%.
    let cpus = current.online_cpus.unwrap_or(1).max(1) as f64;

    // `system_delta <= 0` means we have no elapsed wall-clock CPU time to
    // divide against — either Docker returned identical samples (just
    // started, missing counters) or the counter wrapped. Either way we
    // can't compute a meaningful percent.
    if system_delta <= 0 {
        return None;
    }

    // `cpu_delta < 0` indicates a counter reset (container restart between
    // samples). `cpu_delta == 0` is the legitimate idle case — the
    // container did zero CPU work during the sample window. Report 0.0%
    // explicitly rather than `None`, otherwise idle services render as
    // "—" in the UI and look like a sampling bug.
    if cpu_delta < 0 {
        return None;
    }

    let percent = (cpu_delta as f64 / system_delta as f64) * cpus * 100.0;
    if percent.is_finite() && percent >= 0.0 {
        Some(percent)
    } else {
        None
    }
}

/// Subtract page cache from raw memory usage so the number matches
/// `docker stats`'s "MEM USAGE" column.
///
/// Docker reports `usage` straight from cgroups, which includes page
/// cache. A Postgres container with an 8 GB working set + 8 GB of file
/// cache reads back as `usage == limit` on a 16 GB cap, even though only
/// half is real RSS. The Docker CLI compensates by subtracting:
/// - cgroup v1: `stats.cache`
/// - cgroup v2: `stats.inactive_file`
///
/// We try cgroup v2 first (modern hosts), fall back to v1. If neither
/// key is present, return the raw usage unchanged — better to slightly
/// over-report than to crash on a missing field.
fn memory_usage_excluding_cache(mem: &bollard::models::ContainerMemoryStats) -> Option<u64> {
    let raw_usage = mem.usage?;
    let cache = mem.stats.as_ref().and_then(|s| {
        // cgroup v2 uses `inactive_file`; older v1 hosts use `cache`.
        // Prefer v2; fall back to v1. Some hosts report both, in which
        // case `inactive_file` is the better signal (matches docker
        // CLI exactly).
        s.get("inactive_file").or_else(|| s.get("cache")).copied()
    });
    match cache {
        Some(c) if c <= raw_usage => Some(raw_usage - c),
        _ => Some(raw_usage),
    }
}

/// Project a stats response onto `ContainerStatsSample`, with CPU as the
/// rate since `previous_cpu`: the CPU counters of an earlier sample of the
/// same container. `previous_cpu` is `None` when only a single sample is
/// available; CPU is then `None`, since the response's own `precpu_stats` is
/// zeroed on a one-shot read. Memory comes from `current` alone.
pub(super) fn compute_stats_sample(
    role: String,
    container_name: String,
    current: &bollard::models::ContainerStatsResponse,
    previous_cpu: Option<&bollard::models::ContainerCpuStats>,
) -> ContainerStatsSample {
    let cur_cpu = current.cpu_stats.as_ref();
    let online_cpus = cur_cpu.and_then(|c| c.online_cpus);

    let cpu_percent = match (cur_cpu, previous_cpu) {
        (Some(c), Some(p)) => cpu_percent_from_delta(c, p),
        _ => None,
    };

    let mem_stats = current.memory_stats.as_ref();
    let memory_usage_bytes = mem_stats.and_then(memory_usage_excluding_cache);
    let memory_limit_bytes = mem_stats.and_then(|m| m.limit);
    let memory_percent = match (memory_usage_bytes, memory_limit_bytes) {
        (Some(usage), Some(limit)) if limit > 0 => Some((usage as f64 / limit as f64) * 100.0),
        _ => None,
    };

    ContainerStatsSample {
        role,
        container_name,
        cpu_percent,
        memory_usage_bytes,
        memory_limit_bytes,
        memory_percent,
        online_cpus,
        unavailable_reason: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use std::sync::Arc;
    use temps_entities::external_services;

    /// Review of #2555: a shared-memory change whose replacement container
    /// failed returned the replacement's error, and with it what the
    /// container printed, as `shm_not_applied` in the response body (and in
    /// the server log). The guard keeps only a classified cause, so neither
    /// can quote it.
    #[test]
    fn a_failed_shm_replacement_never_returns_the_container_output() {
        use crate::externalsvc::recreate_guard::{
            ManagedEngine, RecreateGuardError, ReplacementCause,
        };
        let printed = "exporter credential 'synthetic-token-4832'";
        let service = encrypted_service_model(17, serde_json::json!({}));
        let failure = RecreateGuardError::ReplacementFailed {
            engine: ManagedEngine::Postgres,
            service: service.name.clone(),
            container: "postgres-orders".to_string(),
            operation: "applying its shared memory size".to_string(),
            cause: ReplacementCause::classify(&format!(
                "Initialization failed: container exited with code 1: {printed}"
            )),
            rollback: "The original container was restored".to_string(),
            original_in_place: true,
        };
        // What `update_service_resource_limits` puts in `shm_not_applied`
        // and logs.
        let shm_not_applied = recreate_failure(&service, failure).to_string();
        assert!(
            shm_not_applied.contains("postgres-orders"),
            "{shm_not_applied}"
        );
        assert!(
            shm_not_applied.contains(&ReplacementCause::DidNotStart.to_string()),
            "{shm_not_applied}"
        );
        assert!(
            !shm_not_applied.contains("synthetic-token"),
            "{shm_not_applied}"
        );
    }

    #[tokio::test]
    async fn set_log_ingestion_rejects_out_of_range_before_touching_the_db() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let err = manager
            .set_log_ingestion(
                7,
                ServiceLogIngestion {
                    log_ingest_lines_per_sec: Some(-5),
                    log_ingest_kib_per_sec: None,
                },
            )
            .await
            .expect_err("negative budget must be rejected");
        assert!(
            matches!(&err, ExternalServiceError::ParameterValidationFailed { service_id: 7, reason } if reason.contains("log_ingest_lines_per_sec -5")),
            "{err:?}"
        );
        drop(manager);
        let db = Arc::try_unwrap(db).expect("manager released the database");
        assert!(
            db.into_transaction_log().is_empty(),
            "nothing may be queried"
        );
    }

    #[tokio::test]
    async fn set_log_ingestion_reports_missing_service_by_id() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([lock_timeout_set()])
                .append_query_results([Vec::<external_services::Model>::new()])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let err = manager
            .set_log_ingestion(42, ServiceLogIngestion::default())
            .await
            .expect_err("missing row");
        assert!(
            matches!(err, ExternalServiceError::ServiceNotFound { id: 42 }),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn set_log_ingestion_returns_previous_and_new_values() {
        let mut before = encrypted_service_model(7, serde_json::json!({}));
        before.log_ingest_lines_per_sec = Some(100);
        let mut after = before.clone();
        after.log_ingest_lines_per_sec = None;
        after.log_ingest_kib_per_sec = Some(0);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([lock_timeout_set()])
                .append_query_results([vec![before]])
                .append_query_results([vec![after]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let wanted = ServiceLogIngestion {
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: Some(0),
        };
        let update = manager.set_log_ingestion(7, wanted).await.expect("saved");
        assert_eq!(update.previous.log_ingest_lines_per_sec, Some(100));
        assert_eq!(update.current, wanted);
        assert_eq!(update.service_name, "postgres-test");
    }

    /// The mock result for `begin_bounded_transaction`'s `SET LOCAL`.
    fn lock_timeout_set() -> sea_orm::MockExecResult {
        sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        }
    }

    /// A save that cannot get the service row's lock gives up after
    /// `SERVICE_LOCK_TIMEOUT` with a typed "service busy" error naming the
    /// service, instead of waiting on the row forever.
    #[tokio::test]
    async fn set_log_ingestion_gives_up_on_a_held_row_lock() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([lock_timeout_set()])
                .append_query_errors([sea_orm::DbErr::Custom(
                    "canceling statement due to lock timeout".to_owned(),
                )])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let err = manager
            .set_log_ingestion(7, ServiceLogIngestion::default())
            .await
            .expect_err("a held lock must not be waited on forever");
        assert!(
            matches!(
                err,
                ExternalServiceError::LockTimeout {
                    service_id: 7,
                    operation: "saving the log ingestion budget of",
                    ..
                }
            ),
            "{err:?}"
        );

        drop(manager);
        let db = Arc::try_unwrap(db).expect("manager released the database");
        let log = format!("{:?}", db.into_transaction_log());
        let bounded = log
            .find("SET LOCAL lock_timeout")
            .expect("the lock wait must be bounded");
        let locked = log.find("FOR UPDATE").expect("the row is locked");
        assert!(bounded < locked, "the bound must precede the lock: {log}");
    }

    fn cpu_stats_at(
        total: u64,
        system: u64,
        online_cpus: u32,
    ) -> bollard::models::ContainerCpuStats {
        bollard::models::ContainerCpuStats {
            cpu_usage: Some(bollard::models::ContainerCpuUsage {
                total_usage: Some(total),
                ..Default::default()
            }),
            system_cpu_usage: Some(system),
            online_cpus: Some(online_cpus),
            ..Default::default()
        }
    }

    /// 50% on a 2-CPU host: cpu_delta = 1e9 (1 second of CPU time at the
    /// nanosecond resolution Docker reports), system_delta = 4e9 (the
    /// host's "system CPU" counter advances at `wall_ticks * cpus`).
    /// (cpu_delta / system_delta) * online_cpus = 0.25 * 2 = 0.5 = 50%.
    /// Matches docker stats output for a container at half utilization
    /// on 2 cores.
    #[test]
    fn cpu_percent_delta_50pct_two_cpus() {
        let prev = cpu_stats_at(0, 0, 2);
        let curr = cpu_stats_at(1_000_000_000, 4_000_000_000, 2);
        let pct = cpu_percent_from_delta(&curr, &prev).unwrap();
        assert!((pct - 50.0).abs() < 0.01, "expected ~50%, got {pct}");
    }

    /// A container fully saturating both of its 2 CPUs reads as 200%
    /// (matches docker stats display for multi-core saturation).
    #[test]
    fn cpu_percent_delta_fully_pinned_two_cpus_reads_200pct() {
        let prev = cpu_stats_at(0, 0, 2);
        // cpu_delta == system_delta means the container used every
        // available CPU-second the system gave it across all cores.
        let curr = cpu_stats_at(2_000_000_000, 2_000_000_000, 2);
        let pct = cpu_percent_from_delta(&curr, &prev).unwrap();
        assert!((pct - 200.0).abs() < 0.01, "expected ~200%, got {pct}");
    }

    /// Zero/negative deltas (container just started, stopped, or clock
    /// went backwards) must report `None` instead of NaN/Inf/negative.
    /// The pre-fix code returned a misleading "cumulative since boot"
    /// ratio here — usually ~0% for any long-running container.
    #[test]
    fn cpu_percent_delta_zero_returns_none() {
        let prev = cpu_stats_at(5_000_000_000, 10_000_000_000, 4);
        let same = cpu_stats_at(5_000_000_000, 10_000_000_000, 4);
        assert!(cpu_percent_from_delta(&same, &prev).is_none());
    }

    /// Idle running container: zero cpu_delta but positive system_delta
    /// (the host's wall clock kept ticking, the container did no work).
    /// Must report 0.0% — returning None here is what caused idle
    /// services to render as "—" in the UI instead of "0.0%".
    #[test]
    fn cpu_percent_delta_idle_container_reads_zero() {
        let prev = cpu_stats_at(5_000_000_000, 10_000_000_000, 4);
        // Same cpu_total, advanced system_total by 4s on 4 cores.
        let curr = cpu_stats_at(5_000_000_000, 14_000_000_000, 4);
        let pct = cpu_percent_from_delta(&curr, &prev).unwrap();
        assert_eq!(pct, 0.0, "idle container must read 0.0%, got {pct}");
    }

    /// A backwards cpu_delta (counter reset / container restart between
    /// samples) is still `None` — we can't compute a meaningful percent
    /// across a restart.
    #[test]
    fn cpu_percent_delta_negative_cpu_returns_none() {
        let prev = cpu_stats_at(10_000_000_000, 50_000_000_000, 4);
        let curr = cpu_stats_at(1_000_000_000, 54_000_000_000, 4);
        assert!(cpu_percent_from_delta(&curr, &prev).is_none());
    }

    #[test]
    fn cpu_percent_delta_missing_counters_returns_none() {
        let prev = bollard::models::ContainerCpuStats {
            cpu_usage: None,
            system_cpu_usage: Some(0),
            online_cpus: Some(1),
            ..Default::default()
        };
        let curr = cpu_stats_at(1_000_000_000, 1_000_000_000, 1);
        assert!(cpu_percent_from_delta(&curr, &prev).is_none());
    }

    fn mem_stats(
        usage: u64,
        limit: u64,
        cache: Option<(&'static str, u64)>,
    ) -> bollard::models::ContainerMemoryStats {
        let mut stats_map = std::collections::HashMap::new();
        if let Some((key, val)) = cache {
            stats_map.insert(key.to_string(), val);
        }
        bollard::models::ContainerMemoryStats {
            usage: Some(usage),
            limit: Some(limit),
            stats: if cache.is_some() {
                Some(stats_map)
            } else {
                None
            },
            ..Default::default()
        }
    }

    /// cgroup v2 `inactive_file` is preferred over the v1 `cache` key.
    /// A Postgres container with 8 GB working set + 8 GB page cache on a
    /// 16 GB limit must read as 8 GB usage (matching docker stats), not
    /// 16 GB / 16 GB which was the pre-fix bug.
    #[test]
    fn memory_usage_subtracts_inactive_file_cgroup_v2() {
        let mem = mem_stats(
            16 * 1024 * 1024 * 1024, // 16 GB raw usage
            16 * 1024 * 1024 * 1024, // 16 GB limit
            Some(("inactive_file", 8 * 1024 * 1024 * 1024)),
        );
        let usage = memory_usage_excluding_cache(&mem).unwrap();
        assert_eq!(usage, 8 * 1024 * 1024 * 1024);
    }

    /// cgroup v1 hosts surface the cache as `cache`. Subtract it.
    #[test]
    fn memory_usage_subtracts_cache_cgroup_v1() {
        let mem = mem_stats(
            10 * 1024 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
            Some(("cache", 3 * 1024 * 1024 * 1024)),
        );
        let usage = memory_usage_excluding_cache(&mem).unwrap();
        assert_eq!(usage, 7 * 1024 * 1024 * 1024);
    }

    /// When both keys are present (some hosts report both), prefer
    /// `inactive_file` — that's what the Docker CLI does and it's the
    /// more accurate signal on cgroup v2.
    #[test]
    fn memory_usage_prefers_inactive_file_over_cache_when_both_present() {
        let mut stats_map = std::collections::HashMap::new();
        stats_map.insert("inactive_file".to_string(), 4 * 1024 * 1024 * 1024);
        stats_map.insert("cache".to_string(), 6 * 1024 * 1024 * 1024);
        let mem = bollard::models::ContainerMemoryStats {
            usage: Some(10 * 1024 * 1024 * 1024),
            limit: Some(16 * 1024 * 1024 * 1024),
            stats: Some(stats_map),
            ..Default::default()
        };
        // 10 GB - 4 GB inactive_file = 6 GB. If the helper preferred
        // `cache` we'd see 4 GB.
        let expected: u64 = 6 * 1024 * 1024 * 1024;
        assert_eq!(memory_usage_excluding_cache(&mem).unwrap(), expected);
    }

    /// Without cache info, return raw usage rather than crashing.
    #[test]
    fn memory_usage_returns_raw_when_no_cache_info() {
        let mem = mem_stats(5 * 1024 * 1024 * 1024, 16 * 1024 * 1024 * 1024, None);
        assert_eq!(
            memory_usage_excluding_cache(&mem).unwrap(),
            5u64 * 1024 * 1024 * 1024
        );
    }

    /// Defensive: if `cache` is somehow larger than `usage` (sentinel
    /// values, stat skew), don't underflow — return raw usage.
    #[test]
    fn memory_usage_handles_cache_larger_than_usage() {
        let mem = mem_stats(
            1024 * 1024,
            16 * 1024 * 1024 * 1024,
            Some(("cache", 10 * 1024 * 1024 * 1024)),
        );
        // cache > usage → fall through to raw usage rather than wrap.
        assert_eq!(memory_usage_excluding_cache(&mem).unwrap(), 1024 * 1024);
    }

    fn stats_response_at(
        total: u64,
        system: u64,
        online_cpus: u32,
    ) -> bollard::models::ContainerStatsResponse {
        bollard::models::ContainerStatsResponse {
            cpu_stats: Some(bollard::models::ContainerCpuStats {
                cpu_usage: Some(bollard::models::ContainerCpuUsage {
                    total_usage: Some(total),
                    ..Default::default()
                }),
                system_cpu_usage: Some(system),
                online_cpus: Some(online_cpus),
                ..Default::default()
            }),
            memory_stats: Some(mem_stats(
                100 * 1024 * 1024,
                1024 * 1024 * 1024,
                Some(("inactive_file", 10 * 1024 * 1024)),
            )),
            ..Default::default()
        }
    }

    /// Regression: `compute_stats_sample(current=later, previous=earlier)` is
    /// the correct argument order. The earlier production bug had the call
    /// site swapped, which made `cpu_delta` negative and read back as `None`
    /// — UI showed "—" for CPU while memory still rendered (it doesn't need
    /// the delta).
    #[test]
    fn compute_stats_sample_correct_argument_order_reports_positive_cpu() {
        let earlier = stats_response_at(0, 0, 2);
        let later = stats_response_at(1_000_000_000, 4_000_000_000, 2);

        let sample = compute_stats_sample(
            "primary".into(),
            "test".into(),
            &later,
            earlier.cpu_stats.as_ref(),
        );
        assert_eq!(sample.cpu_percent, Some(50.0));
        assert_eq!(sample.online_cpus, Some(2));
    }

    /// Reversed args (the pre-fix bug shape) produce `None`, not garbage.
    /// Documenting this so the kill-switch is obvious if someone reintroduces
    /// the swap.
    #[test]
    fn compute_stats_sample_swapped_arguments_reads_none() {
        let earlier = stats_response_at(0, 0, 2);
        let later = stats_response_at(1_000_000_000, 4_000_000_000, 2);

        let sample = compute_stats_sample(
            "primary".into(),
            "test".into(),
            &earlier,
            later.cpu_stats.as_ref(),
        );
        assert_eq!(sample.cpu_percent, None);
    }

    /// The runtime limits are what the edit dialog sends back, so a quota
    /// set by hand is not reported as `nano_cpus`: saving a memory change
    /// would send it as `NanoCpus`, which Docker rejects on a container with
    /// a quota, failing the whole update. The quota is still reported on its
    /// own, for the health monitor to read as the container's CPU limit.
    #[test]
    fn runtime_limits_report_nano_cpus_but_not_a_hand_set_quota() {
        let member = MemberContainer {
            role: "standalone".to_string(),
            container_name: "postgres-shop".to_string(),
            node_id: None,
        };
        let limits_of = |host_config: bollard::models::HostConfig| {
            let info = bollard::models::ContainerInspectResponse {
                host_config: Some(host_config),
                ..Default::default()
            };
            let runtime = ServiceContainerRuntime::from_inspect(&info);
            (
                runtime_info(&member, runtime.clone(), None).resource_limits,
                runtime,
            )
        };

        let (limits, _) = limits_of(bollard::models::HostConfig {
            nano_cpus: Some(2_000_000_000),
            memory: Some(512 * 1024 * 1024),
            ..Default::default()
        });
        assert_eq!(limits.nano_cpus, Some(2_000_000_000));
        assert_eq!(limits.memory_mb, Some(512));

        let (limits, runtime) = limits_of(bollard::models::HostConfig {
            nano_cpus: Some(0),
            cpu_quota: Some(50_000),
            cpu_period: Some(0),
            ..Default::default()
        });
        assert_eq!(limits.nano_cpus, None);
        assert_eq!(runtime.cpu_quota_us, Some(50_000));
        assert_eq!(runtime.cpu_period_us, None);

        let update = build_container_update_body(&limits);
        assert_eq!(update.nano_cpus, Some(0));
    }

    /// A manager over `db` and a fake Docker API, holding the key
    /// [`encrypted_service_model`] encrypts parameters with.
    async fn shm_manager(
        db: sea_orm::MockDatabase,
    ) -> (ExternalServiceManager, temps_docker_capture::FakeDocker) {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let db = Arc::new(db.into_connection());
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        );
        (manager, fake)
    }

    /// A Redis service in `status` whose stored limits ask for 64 MiB of
    /// /dev/shm.
    fn redis_with_shm(status: &str) -> external_services::Model {
        let mut service =
            encrypted_service_model(7, serde_json::json!({ "resources": { "shm_size_mb": 64 } }));
        service.name = "redis-cache".to_string();
        service.service_type = "redis".to_string();
        service.status = status.to_string();
        service
    }

    /// The rows a resource-limit edit of `service` reads: no active major
    /// upgrade, the service, the row locked and returned by the save, and
    /// the service again to resolve its container.
    fn limits_edit_db(service: &external_services::Model) -> sea_orm::MockDatabase {
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results([
                vec![service.clone()],
                vec![service.clone()],
                vec![service.clone()],
                vec![service.clone()],
                vec![service.clone()],
            ])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
    }

    fn mib(mb: i64) -> i64 {
        mb * 1024 * 1024
    }

    /// The container every lookup finds, created with 64 MiB of /dev/shm and
    /// not running.
    fn answer_stopped_container(fake: &temps_docker_capture::FakeDocker) {
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/",
            200,
            serde_json::json!({
                "Id": "stopped-redis",
                "Name": "/redis-cache",
                "State": { "Running": false, "Status": "exited" },
                "HostConfig": { "ShmSize": mib(64) },
            }),
        );
    }

    /// Nothing removed, created, started or restarted a container.
    fn assert_no_container_changed(fake: &temps_docker_capture::FakeDocker) {
        let changed: Vec<_> = fake
            .calls()
            .into_iter()
            .filter(|call| call.method != "GET")
            .map(|call| call.to_string())
            .collect();
        assert!(changed.is_empty(), "{changed:?}");
    }

    fn shm_256() -> crate::externalsvc::ServiceResourceLimits {
        crate::externalsvc::ServiceResourceLimits {
            shm_size_mb: Some(256),
            ..Default::default()
        }
    }

    /// Review of #2555: a /dev/shm size change of a stopped service
    /// recreated its container through initialisation, which starts it, so
    /// a limits edit undid a completed stop. It is saved and applies on the
    /// next start.
    #[tokio::test]
    async fn a_shm_change_of_a_stopped_service_starts_nothing() {
        let service = redis_with_shm("stopped");
        let (manager, fake) = shm_manager(limits_edit_db(&service)).await;
        answer_stopped_container(&fake);

        let response = manager
            .update_service_resource_limits(7, shm_256())
            .await
            .expect("the limits are saved");

        let reason = response
            .shm_not_applied
            .expect("the size is not applied now");
        assert!(reason.contains("applies when it next starts"), "{reason}");
        assert!(reason.contains("'redis-cache' is stopped"), "{reason}");
        assert_no_container_changed(&fake);
    }

    /// Review of #2555: a stopped Garage service was told its new /dev/shm
    /// size applies when it next starts, but Garage has no recreate plan,
    /// so its start refuses the recreate and reuses the container. It is
    /// told the size was saved and how to apply it.
    #[tokio::test]
    async fn a_shm_change_of_a_stopped_garage_service_promises_no_next_start() {
        let mut service = encrypted_service_model(
            7,
            serde_json::json!({
                "backend": "garage",
                "port": "3900",
                "resources": { "shm_size_mb": 64 },
            }),
        );
        service.name = "objects".to_string();
        service.service_type = "s3".to_string();
        service.status = "stopped".to_string();
        let (manager, fake) = shm_manager(limits_edit_db(&service)).await;
        answer_stopped_container(&fake);

        let response = manager
            .update_service_resource_limits(7, shm_256())
            .await
            .expect("the limits are saved");

        let reason = response
            .shm_not_applied
            .expect("the size is not applied now");
        assert!(!reason.contains("applies when it next starts"), "{reason}");
        assert!(reason.contains("cannot be recreated safely"), "{reason}");
        assert!(reason.contains("was saved"), "{reason}");
        assert_no_container_changed(&fake);

        // A Redis service stopped the same way is recreated at its start.
        let redis = redis_with_shm("stopped");
        let parameters = serde_json::json!({ "resources": { "shm_size_mb": 256 } });
        assert!(manager.engine_recreates_container(&redis, &parameters));
        let garage_parameters = serde_json::json!({ "backend": "garage", "port": "3900" });
        assert!(!manager.engine_recreates_container(&service, &garage_parameters));
    }

    /// An edit queued behind a stop reads the service as the stop left it
    /// once it gets the service's lock, so it starts nothing either.
    #[tokio::test]
    async fn a_shm_change_queued_behind_a_stop_keeps_the_service_stopped() {
        // The row as the stop wrote it, by the time the edit reads it.
        let service = redis_with_shm("stopped");
        let (manager, fake) = shm_manager(limits_edit_db(&service)).await;
        answer_stopped_container(&fake);
        let manager = Arc::new(manager);

        let lock = manager.service_lock_for_test(7).await;
        let stopping = lock.lock().await;
        let edit = tokio::spawn({
            let manager = manager.clone();
            async move { manager.update_service_resource_limits(7, shm_256()).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!edit.is_finished(), "the edit waits for the stop");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        drop(stopping);

        let response = edit
            .await
            .expect("the edit task completes")
            .expect("the limits are saved");
        let reason = response
            .shm_not_applied
            .expect("the size is not applied now");
        assert!(reason.contains("applies when it next starts"), "{reason}");
        assert_no_container_changed(&fake);
    }

    /// Review of #2555: a stopped worker service was told its new /dev/shm
    /// size applies when it next starts, but a start reuses its container.
    /// Only a standalone, Temps-created service on this node is; a worker's,
    /// a cluster's and an imported one are told to recreate it.
    #[test]
    fn only_a_service_recreated_at_its_next_start_is_told_so() {
        let stopped = redis_with_shm("stopped");
        assert!(
            shm_saved_for_next_start(&stopped, false, true).contains("applies when it next starts")
        );
        let mut worker = stopped.clone();
        worker.node_id = Some(3);
        let mut cluster = stopped.clone();
        cluster.topology = "cluster".to_string();
        for (reason, expected) in [
            (
                shm_saved_for_next_start(&worker, false, true),
                "recreate the service on that node",
            ),
            (
                shm_saved_for_next_start(&cluster, false, true),
                "recreate its members",
            ),
            (
                shm_saved_for_next_start(&stopped, true, true),
                "recreate the container",
            ),
        ] {
            assert!(!reason.contains("applies when it next starts"), "{reason}");
            assert!(reason.contains(expected), "{reason}");
            assert!(reason.contains("was saved"), "{reason}");
        }
    }

    #[test]
    fn only_a_running_service_is_recreated_for_a_shm_change() {
        assert!(shm_change_recreates_now(&redis_with_shm("running")));
        for status in ["stopped", "error", "starting", "creating"] {
            assert!(
                !shm_change_recreates_now(&redis_with_shm(status)),
                "{status}"
            );
        }

        assert!(shm_differs(Some(256), Some(mib(64))));
        assert!(!shm_differs(Some(64), Some(mib(64))));
        assert!(
            !shm_differs(None, Some(mib(64))),
            "an unset size is Docker's default"
        );
        assert!(
            shm_differs(None, Some(mib(256))),
            "a size cleared while stopped is undone on the next start"
        );
        assert!(
            !shm_differs(Some(256), Some(0)),
            "an unknown live size never differs"
        );
        assert!(!shm_differs(Some(256), None));
    }

    /// The saved size is applied when the service starts: a container
    /// created with another size goes to the recreate (which reaches the
    /// stored configuration, here an empty database), any other case
    /// leaves the start to go on as usual without touching a container.
    #[tokio::test]
    async fn a_saved_shm_size_is_applied_on_the_next_start() {
        let (manager, fake) = shm_manager(sea_orm::MockDatabase::new(
            sea_orm::DatabaseBackend::Postgres,
        ))
        .await;
        for (container, shm) in [("redis-same", 256), ("redis-other", 64)] {
            fake.respond(
                temps_docker_capture::Method::GET,
                &format!("/containers/{container}/json"),
                200,
                serde_json::json!({
                    "Id": container,
                    "Name": format!("/{container}"),
                    "State": { "Running": false, "Status": "exited" },
                    "HostConfig": { "ShmSize": mib(shm) },
                }),
            );
        }
        let lock = manager.service_lock_for_test(7).await;
        let held = lock.lock().await;
        let service = redis_with_shm("stopped");
        let params = |value: serde_json::Value| -> HashMap<String, serde_json::Value> {
            serde_json::from_value(value).expect("parameters are an object")
        };
        let sized = params(serde_json::json!({ "resources": { "shm_size_mb": 256 } }));

        // Nothing to apply, or nothing Temps may recreate: not even inspected.
        let imported = params(serde_json::json!({
            "container_name": "redis-other",
            "resources": { "shm_size_mb": 256 },
        }));
        let mut remote = service.clone();
        remote.node_id = Some(3);
        let mut cluster = service.clone();
        cluster.topology = "cluster".to_string();
        for (service, parameters) in [
            (&service, imported),
            (&remote, sized.clone()),
            (&cluster, sized.clone()),
        ] {
            let recreated = manager
                .apply_saved_shm_before_start(service, &parameters, "redis-other", &held)
                .await
                .expect("nothing to apply");
            assert!(!recreated);
        }
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());

        // The container already has the size, or does not exist.
        for container in ["redis-same", "redis-gone"] {
            let recreated = manager
                .apply_saved_shm_before_start(&service, &sized, container, &held)
                .await
                .expect("nothing to apply");
            assert!(!recreated, "{container}");
        }

        // No size stored, and the container has Docker's default.
        let cleared = params(serde_json::json!({}));
        let recreated = manager
            .apply_saved_shm_before_start(&service, &cleared, "redis-other", &held)
            .await
            .expect("Docker's default is what an unset size asks for");
        assert!(!recreated);

        // Another size, or a size cleared while the service was stopped:
        // the recreate runs.
        for (parameters, container) in [(&sized, "redis-other"), (&cleared, "redis-same")] {
            let applying = manager
                .apply_saved_shm_before_start(&service, parameters, container, &held)
                .await;
            assert!(
                matches!(applying, Err(ExternalServiceError::DatabaseError { .. })),
                "the recreate of {container} reads the stored configuration: {applying:?}"
            );
        }
        assert_no_container_changed(&fake);
    }

    /// A manager over `db` and a fake Docker API, and the connection, so a
    /// test can read the statements it ran once the manager is dropped.
    async fn logged_manager(
        db: sea_orm::MockDatabase,
    ) -> (
        ExternalServiceManager,
        temps_docker_capture::FakeDocker,
        Arc<sea_orm::DatabaseConnection>,
    ) {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let db = Arc::new(db.into_connection());
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        );
        (manager, fake, db)
    }

    /// The statements `db` ran that write a row, once nothing else holds it.
    fn row_writes(db: Arc<sea_orm::DatabaseConnection>) -> Vec<String> {
        Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the connection is still shared"))
            .into_transaction_log()
            .iter()
            .map(|statement| format!("{statement:?}"))
            .filter(|statement| statement.contains("sql: \"UPDATE"))
            .collect()
    }

    fn one_write() -> sea_orm::MockDatabase {
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).append_exec_results([
            sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            },
        ])
    }

    fn rejected_create() -> super::super::apply_rollback::ApplyFailure {
        super::super::apply_rollback::ApplyFailure::Manager(ExternalServiceError::InternalError {
            reason: "Docker rejected the create".to_string(),
        })
    }

    /// Review of #2555: a /dev/shm recreate of a running Redis whose create
    /// Docker rejected recorded the service `stopped` from inside the guard
    /// (its original was set aside, so nothing held the name), and the
    /// guard then put the original back running. Inside the guard the
    /// failed initialization records nothing; outside it, the same failure
    /// is recorded as before.
    #[tokio::test]
    async fn a_failed_initialization_inside_a_recreate_leaves_the_state_to_the_guard() {
        use crate::externalsvc::recreate_guard::{
            recreate_preserving_data, recreating, ManagedEngine, RecreateRequest,
            ReplacementStorage,
        };
        let service = redis_with_shm("running");

        let (manager, fake, db) = logged_manager(one_write()).await;
        let docker = fake.docker();
        let guarded = recreate_preserving_data(
            RecreateRequest {
                docker: &docker,
                engine: ManagedEngine::Redis,
                service_name: &service.name,
                container_name: "redis-cache",
                replacement: ReplacementStorage {
                    data_dir: "/data".to_string(),
                    mounts: Vec::new(),
                },
                operation: "a test",
            },
            || async {
                assert!(recreating("redis-cache"));
                assert!(!recreating("redis-other"));
                Err::<(), _>(
                    manager
                        .roll_back_failed_apply(
                            &service,
                            ServiceType::Redis,
                            false,
                            None,
                            None,
                            None,
                            "redis-cache",
                            rejected_create(),
                        )
                        .await,
                )
            },
        )
        .await;
        assert!(guarded.is_err(), "the create failed");
        assert!(!recreating("redis-cache"));
        drop(manager);
        let written = row_writes(db);
        assert!(written.is_empty(), "{written:?}");

        // Outside a recreate the failure is recorded: nothing holds the name.
        let (manager, _fake, db) = logged_manager(one_write()).await;
        manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Redis,
                false,
                None,
                None,
                None,
                "redis-cache",
                rejected_create(),
            )
            .await;
        drop(manager);
        let written = row_writes(db);
        assert_eq!(written.len(), 1, "{written:?}");
        assert!(written[0].contains("stopped"), "{written:?}");
    }

    /// Review of #2555: an inspection that failed in the guard's preflight
    /// (Docker's API unreachable) changed nothing, but the recovery read the
    /// container again, failed again, and recorded an untouched running
    /// service `failed`; a later save then restarted it. Nothing is
    /// recorded: the service stays `running`.
    #[tokio::test]
    async fn a_recreate_whose_preflight_could_not_inspect_records_nothing() {
        let service = redis_with_shm("running");
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![service.clone()]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]);
        let (manager, fake, db) = logged_manager(db).await;
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/",
            500,
            serde_json::json!({ "message": "the Docker daemon is not responding" }),
        );
        let lock = manager.service_lock_for_test(7).await;
        let held = lock.lock().await;

        let error = manager
            .recreate_service_container_holding(&service, ContainerRecreate::SHM_SIZE, &held)
            .await
            .expect_err("the preflight could not inspect the container");

        assert!(error.to_string().contains("not responding"), "{error}");
        assert_no_container_changed(&fake);
        drop(held);
        drop(lock);
        drop(manager);
        let written = row_writes(db);
        assert!(written.is_empty(), "the service stays running: {written:?}");
    }

    /// The guard's caller records what a failed recreate left: the
    /// original running again is `running` (no error kept on the row), a
    /// stopped one `stopped`, an original not confirmed back `failed`, and
    /// a refusal changed nothing.
    #[tokio::test]
    async fn a_failed_recreate_records_what_the_guard_left() {
        use crate::externalsvc::recreate_guard::{
            ManagedEngine, RecreateGuardError, ReplacementCause,
        };
        let service = redis_with_shm("running");
        let failed = |original_in_place: bool| RecreateGuardError::ReplacementFailed {
            engine: ManagedEngine::Redis,
            service: service.name.clone(),
            container: "redis-cache".to_string(),
            operation: "a test".to_string(),
            cause: ReplacementCause::classify("port is already allocated"),
            rollback: "The original was restored".to_string(),
            original_in_place,
        };
        for (running, in_place, expected) in [
            (true, true, "running"),
            (false, true, "stopped"),
            (true, false, "failed"),
        ] {
            let (manager, fake, db) = logged_manager(one_write()).await;
            fake.respond(
                temps_docker_capture::Method::GET,
                "/containers/redis-cache/json",
                200,
                serde_json::json!({
                    "Id": "original",
                    "Name": "/redis-cache",
                    "State": { "Running": running },
                }),
            );
            manager
                .record_state_after_recreate(&service, "redis-cache", &failed(in_place))
                .await;
            drop(manager);
            let written = row_writes(db);
            assert_eq!(written.len(), 1, "{expected}: {written:?}");
            assert!(written[0].contains(expected), "{expected}: {written:?}");
            if expected == "running" {
                assert!(
                    !written[0].contains("recreating its container"),
                    "a running original keeps no error: {written:?}"
                );
            }
        }

        let (manager, _fake, db) = logged_manager(one_write()).await;
        let refusal = RecreateGuardError::DataInContainerLayer {
            engine: ManagedEngine::Redis,
            service: service.name.clone(),
            container: "redis-cache".to_string(),
            operation: "a test".to_string(),
            data_dir: "/data".to_string(),
        };
        manager
            .record_state_after_recreate(&service, "redis-cache", &refusal)
            .await;
        drop(manager);
        assert!(row_writes(db).is_empty());
    }

    // ── End container stats helpers ──────────────────────────────────────────
}

#[cfg(test)]
mod remote_tests;
