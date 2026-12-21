// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Putting a local service back as it was when applying its stored
//! configuration fails after its container was stopped (#2555 review).
//!
//! [`ExternalServiceManager::initialize_service_reverting`] stops the
//! service's container and recreates it from what is stored. Anything that
//! fails after that stop (the engine's `init` or `start`, an inspection, a
//! Docker call, storing what `init` inferred) used to return early: a
//! running service was left stopped while it was reported running, and an
//! edited host port stayed stored while the container answered on the
//! previous one. One rule now applies to every engine: the host ports go
//! back to what was stored before the update, and the service to the state
//! it was in. A service that was running has its original container started
//! again and checked to answer on the stored ports
//! ([`ExternalServiceManager::verify_endpoint`]); when it does not, its real
//! state is recorded. A service that was stopped stays stopped.
//!
//! The original is read before anything is stopped ([`OriginalSnapshot`]):
//! when it cannot be read, nothing is stopped, since a rollback could not
//! tell what to put back. After a failure, what happened is decided by what
//! exists, never by which call failed ([`LiveAfterFailure`]): the rule above
//! applies only while the original container is still the one under the
//! service's name. When a replacement holds it, the change is live: the
//! ports it publishes are stored and nothing is rolled back to a container
//! that no longer exists. When nothing does, or it cannot be read, nothing
//! is started or put back, and the real state is recorded (#2555 review).

use super::unapplied_drift::UNFINISHED_REPLACEMENT;
use crate::externalsvc::{EngineError, ExternalService, ServiceConfig, ServiceType};
use crate::parameter_strategies;
use crate::services::*;
use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::collections::{BTreeMap, HashMap};
use temps_entities::external_services;
use tracing::{debug, error, info, warn};

/// The service's container as it was before it was stopped to apply the
/// stored configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OriginalContainer {
    pub(super) name: String,
    pub(super) id: String,
    pub(super) running: bool,
    /// The worker node it runs on; `None` on this host.
    pub(super) node_id: Option<i32>,
}

/// The service's container as read before an apply stops it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OriginalSnapshot {
    /// It exists, as it was.
    Found(OriginalContainer),
    /// Docker (or the node's agent) confirmed there is none.
    Absent,
    /// It could not be read (Docker unavailable, an inspection error, an
    /// agent that did not answer): what to put back after a failure is
    /// unknown, so nothing may be stopped.
    Unavailable { container: String, reason: String },
}

impl OriginalSnapshot {
    /// The original to put back, `None` when there is none.
    pub(super) fn into_original(self) -> Option<OriginalContainer> {
        match self {
            Self::Found(original) => Some(original),
            Self::Absent | Self::Unavailable { .. } => None,
        }
    }

    /// Refuse to go on when the original could not be read, before anything
    /// is stopped or saved (#2555 review).
    pub(super) fn ensure_known(
        &self,
        service_id: i32,
        service_name: &str,
    ) -> Result<(), ExternalServiceError> {
        let Self::Unavailable { container, reason } = self else {
            return Ok(());
        };
        Err(ExternalServiceError::UpdateRefused {
            id: service_id,
            reason: format!(
                "the current container '{container}' of service '{service_name}' could not be \
                 read before replacing it ({reason}), so a failure could not be rolled back. \
                 Nothing was stopped or saved; retry once it can be inspected"
            ),
        })
    }
}

/// What failed after the container was stopped.
pub(super) enum ApplyFailure {
    /// The engine's `init` or `start`; `prefix` begins the reported reason.
    Engine {
        error: Box<EngineError>,
        prefix: &'static str,
    },
    /// Anything the manager itself did in between.
    Manager(ExternalServiceError),
    /// The container was already replaced: the engine's `init` (or the
    /// worker's create) succeeded, and what failed is storing what the
    /// replacement runs with. `live_ports` are the host ports it publishes
    /// when they are known without asking Docker (a worker's create reports
    /// them); `None` reads them from the container.
    Committed {
        error: Box<ExternalServiceError>,
        live_ports: Option<BTreeMap<String, String>>,
    },
}

/// What holds the service's container name once an apply failed, read from
/// Docker (or the node's agent), compared with the original's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LiveAfterFailure {
    /// The original container, as it was before the stop.
    Original,
    /// Another container: the engine replaced the original.
    Replacement { running: bool },
    /// No container.
    Nothing,
    /// It could not be read.
    Unknown(String),
}

impl LiveAfterFailure {
    /// `container` as inspected (`Ok(None)` when absent), compared with
    /// `original`'s id.
    fn from_container(
        original: Option<&OriginalContainer>,
        container: Result<Option<(String, bool)>, String>,
    ) -> Self {
        match container {
            Err(reason) => Self::Unknown(reason),
            Ok(None) => Self::Nothing,
            Ok(Some((id, running))) => match original {
                Some(original) if original.id == id => Self::Original,
                _ => Self::Replacement { running },
            },
        }
    }
}

/// How an apply of a saved update failed: before any of the service's
/// containers was stopped (nothing was applied) or after.
#[derive(Debug)]
pub(super) enum SavedUpdateFailure {
    BeforeStop(ExternalServiceError),
    AfterStop(ExternalServiceError),
}

impl SavedUpdateFailure {
    /// `error`, after the apply did (`reached_stop`) or did not stop a
    /// container.
    pub(super) fn after(reached_stop: bool, error: ExternalServiceError) -> Self {
        if reached_stop {
            Self::AfterStop(error)
        } else {
            Self::BeforeStop(error)
        }
    }
}

/// Whether the host ports were stored again ([`ExternalServiceManager::put_previous_ports_back`]).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PortsPutBack {
    /// The update edited no host port (or none was given to compare with).
    NotEdited,
    /// Each host port parameter and the value it is stored with again.
    Restored(BTreeMap<String, String>),
    /// They could not be stored again: the edited ports are still stored.
    Failed,
}

impl ExternalServiceManager {
    /// The container `instance` runs `config` in, as it is now: the
    /// recorded one of an imported service, or the engine's. Only a 404
    /// from Docker means there is none; any other failure to read it is
    /// [`OriginalSnapshot::Unavailable`].
    pub(super) async fn original_before_apply(
        &self,
        config: &ServiceConfig,
        instance: &dyn ExternalService,
    ) -> OriginalSnapshot {
        let name = config
            .parameters
            .get("container_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| instance.get_docker_container_name());
        let docker = match self.require_docker() {
            Ok(docker) => docker,
            Err(docker_error) => {
                return OriginalSnapshot::Unavailable {
                    container: name,
                    reason: docker_error.to_string(),
                }
            }
        };
        let inspected = docker
            .inspect_container(
                &name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await;
        match inspected {
            Ok(info) => match info.id.clone() {
                Some(id) => OriginalSnapshot::Found(OriginalContainer {
                    name,
                    id,
                    running: info
                        .state
                        .as_ref()
                        .and_then(|state| state.running)
                        .unwrap_or(false),
                    node_id: None,
                }),
                None => OriginalSnapshot::Unavailable {
                    container: name,
                    reason: "Docker reported it without an id".to_string(),
                },
            },
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => OriginalSnapshot::Absent,
            Err(inspect_error) => OriginalSnapshot::Unavailable {
                container: name,
                reason: inspect_error.to_string(),
            },
        }
    }

    /// The container `container_name` on worker `node_id`, as its agent
    /// reports it now. The agent answers a container it does not have with
    /// no id ([`OriginalSnapshot::Absent`]); an agent that cannot be asked,
    /// or fails to read it, is [`OriginalSnapshot::Unavailable`].
    pub(super) async fn original_on_worker(
        &self,
        client: &crate::remote_service_client::RemoteServiceClient,
        node_id: i32,
        container_name: &str,
    ) -> OriginalSnapshot {
        match client.service_status(container_name).await {
            Ok(status) => match status.container_id {
                Some(id) => OriginalSnapshot::Found(OriginalContainer {
                    name: container_name.to_string(),
                    id,
                    running: status.running,
                    node_id: Some(node_id),
                }),
                None => OriginalSnapshot::Absent,
            },
            Err(status_error) => OriginalSnapshot::Unavailable {
                container: container_name.to_string(),
                reason: format!("the agent of node {node_id} did not report it: {status_error}"),
            },
        }
    }

    /// Recreate a service from `config` once its container was stopped: the
    /// engine's `init`, the parameters it inferred, and its `start`, all in
    /// the service's lifecycle scope (`was_stopped`).
    pub(super) async fn apply_after_stop(
        &self,
        service_id: i32,
        was_stopped: bool,
        instance: &dyn ExternalService,
        config: ServiceConfig,
    ) -> Result<(), ApplyFailure> {
        let inferred =
            crate::externalsvc::with_service_was_stopped(was_stopped, instance.init(config))
                .await
                .map_err(|error| ApplyFailure::Engine {
                    error: Box::new(error),
                    prefix: "",
                })?;
        // `init` replaced the container: from here the change is live.
        self.store_inferred_parameters(service_id, instance, inferred)
            .await
            .map_err(|error| ApplyFailure::Committed {
                error: Box::new(error),
                live_ports: None,
            })?;
        // An engine that applies drift on start (MongoDB) reports an
        // unapplied port here.
        crate::externalsvc::with_service_was_stopped(was_stopped, instance.start())
            .await
            .map_err(|error| ApplyFailure::Engine {
                error: Box::new(error),
                prefix: "Failed to start service: ",
            })
    }

    /// Put `service` back as it was before `failure`, which happened after
    /// its container (`original`, as it was) was stopped, and return the
    /// error to report.
    ///
    /// - A service that was stopped (`was_stopped`) stays stopped
    ///   ([`Self::keep_stopped_after_unapplied_port`]).
    /// - Host ports the update edited go back to `previous`, whatever
    ///   failed: the container was not shown to answer on the edited ones.
    /// - A service whose original container was running has it started
    ///   again and checked to answer on the stored ports; when it does not,
    ///   the service is recorded `stopped` (or `failed` while something
    ///   runs that is not confirmed) instead of `running`.
    ///
    /// With ports put back, the error is
    /// [`EngineError::PortChangeRolledBack`] naming them, whatever failed.
    #[allow(
        clippy::too_many_arguments,
        reason = "each is a distinct part of the state being restored"
    )]
    pub(super) async fn roll_back_failed_apply(
        &self,
        service: &external_services::Model,
        service_type: ServiceType,
        was_stopped: bool,
        original: Option<OriginalContainer>,
        previous: Option<&HashMap<String, serde_json::Value>>,
        instance: Option<&dyn ExternalService>,
        container_name: &str,
        failure: ApplyFailure,
    ) -> ExternalServiceError {
        let service_id = service.id;
        // Inside a guarded recreate of this container (#1415) the original
        // is set aside, not gone: the guard puts it back after this returns,
        // and its caller records the state that leaves. Nothing is put back
        // or recorded here, or the row would say `stopped` while the guard
        // runs the original again (#2555 review).
        if crate::externalsvc::recreate_guard::recreating(container_name) {
            debug!(
                service_id,
                container = %container_name,
                "Initialization inside a guarded recreate failed; the guard restores the original"
            );
            return Self::failure_error(service_id, &service.name, failure).0;
        }
        // What happened is decided by what holds the container's name now,
        // not by which call failed: an `init` that only loaded the
        // configuration replaced nothing, and a `start` that failed after a
        // completed replacement left the replacement serving (#2555
        // review). The guard saying the original is not back in place comes
        // first, below: nothing may be started then.
        if !Self::original_not_back_in_place(&failure) {
            let live = self
                .live_after_failure(service, original.as_ref(), container_name)
                .await;
            match live {
                LiveAfterFailure::Replacement { running } => {
                    // Storing what a completed `init` inferred failed: the
                    // replacement initialized. Any other failure came from
                    // `init` or `start` themselves.
                    let initialized = matches!(failure, ApplyFailure::Committed { .. });
                    let (error, live_ports) =
                        Self::failure_error(service_id, &service.name, failure);
                    let lifecycle = self
                        .settle_replacement(
                            service,
                            instance,
                            container_name,
                            was_stopped,
                            running,
                            initialized,
                        )
                        .await;
                    return self
                        .keep_committed_replacement(
                            service,
                            container_name,
                            instance,
                            live_ports,
                            error,
                            lifecycle,
                        )
                        .await;
                }
                LiveAfterFailure::Nothing | LiveAfterFailure::Unknown(_) => {
                    let (error, _) = Self::failure_error(service_id, &service.name, failure);
                    let (status, what) = match &live {
                        LiveAfterFailure::Unknown(reason) => (
                            "failed",
                            format!(
                                "its container '{container_name}' could not be read after the \
                                 update failed ({reason}), so nothing was started or put back"
                            ),
                        ),
                        _ => (
                            "stopped",
                            format!(
                                "its container '{container_name}' no longer exists after the \
                                 update failed; the update stays stored and is applied when \
                                 the service is next started"
                            ),
                        ),
                    };
                    let after_stop = was_stopped && status == "stopped";
                    if !after_stop {
                        self.record_state(service_id, status, &what).await;
                    }
                    return error;
                }
                LiveAfterFailure::Original => {}
            }
        }
        // The original is still the container: nothing was replaced, so a
        // failure to store what `init` returned is rolled back like any
        // other.
        let failure = match failure {
            ApplyFailure::Committed { error, .. } => ApplyFailure::Manager(*error),
            failure => failure,
        };
        let failure = match (failure, instance) {
            (ApplyFailure::Engine { error, prefix }, Some(instance)) => ApplyFailure::Engine {
                error: Box::new(
                    self.keep_stopped_after_unapplied_port(
                        service_id,
                        was_stopped,
                        *error,
                        instance,
                    )
                    .await,
                ),
                prefix,
            },
            (failure, _) => failure,
        };
        let ports = match previous {
            Some(previous) => self.put_previous_ports_back(service_id, previous).await,
            None => PortsPutBack::NotEdited,
        };
        // The original runs its own image: an edited image is set back too,
        // so a retry is an edit again, never "already selected" (#2555
        // review).
        // `service` is the row as the update saved it: only an update that
        // edited the image has one to put back.
        let edited = |previous: &HashMap<String, serde_json::Value>, key: &str| {
            self.parameters_of(service)
                .map_or(true, |saved| saved.get(key) != previous.get(key))
        };
        let restored_image = match previous.filter(|previous| edited(previous, "docker_image")) {
            Some(previous) => self.put_previous_image_back(service_id, previous).await,
            None => None,
        };
        // So do edited environment overrides on a worker, whose container
        // cannot be read from here: left stored, a retry sending them again
        // found nothing to apply and answered 200 while the original ran
        // without them. On this host the retry reads them off the container
        // ([`Self::unapplied_drift`]), and they stay stored for the next
        // start (#2555 review).
        let env_key = crate::env_overrides::ENV_OVERRIDES_PARAMETER;
        let restored_env = match previous
            .filter(|previous| service.node_id.is_some() && edited(previous, env_key))
        {
            Some(previous) => {
                self.put_previous_env_overrides_back(service_id, previous)
                    .await
            }
            None => false,
        };
        let lifecycle = match original.as_ref().filter(|o| o.running && !was_stopped) {
            // The guard did not confirm the original is back as it was: a
            // replacement it could not remove may still run on the same
            // data. Starting the original then would put two servers on one
            // volume (on different host ports, once one was edited).
            Some(original) if Self::original_not_back_in_place(&failure) => Some(
                self.record_state_after_rollback(
                    service_id,
                    true,
                    &format!(
                        "the replacement was not confirmed removed, so its original container \
                         '{}' was not started again: two servers must never share its data, \
                         and its containers need an operator",
                        original.name
                    ),
                )
                .await,
            ),
            Some(original) => {
                self.run_original_again(service, service_type, original)
                    .await
            }
            None => None,
        };
        let container = original
            .as_ref()
            .map(|original| original.name.clone())
            .or_else(|| instance.map(|instance| instance.get_docker_container_name()))
            .unwrap_or_else(|| service.name.clone());

        let (reason, prefix, failure) = match failure {
            ApplyFailure::Engine { error, prefix } => {
                (format!("{prefix}{error}"), prefix, Ok(*error))
            }
            ApplyFailure::Manager(error) => (error.to_string(), "", Err(error)),
            ApplyFailure::Committed { error, .. } => (error.to_string(), "", Err(*error)),
        };
        match ports {
            PortsPutBack::Restored(restored) => {
                let mut reason = reason;
                if let Some(lifecycle) = &lifecycle {
                    reason.push_str("; ");
                    reason.push_str(lifecycle);
                }
                if restored_env {
                    reason.push_str("; its previous environment overrides are stored again too");
                }
                ExternalServiceError::Engine {
                    service_id: Some(service_id),
                    source: Box::new(EngineError::PortChangeRolledBack {
                        service: service.name.clone(),
                        container,
                        restored,
                        restored_image: restored_image.map(String::into_boxed_str),
                        reason,
                    }),
                }
            }
            PortsPutBack::NotEdited | PortsPutBack::Failed if restored_env => {
                let mut reason = reason;
                if let Some(lifecycle) = &lifecycle {
                    reason.push_str("; ");
                    reason.push_str(lifecycle);
                }
                ExternalServiceError::Engine {
                    service_id: Some(service_id),
                    source: Box::new(EngineError::EnvOverridesRolledBack {
                        service: service.name.clone(),
                        container,
                        reason,
                    }),
                }
            }
            PortsPutBack::NotEdited | PortsPutBack::Failed => match failure {
                Ok(mut error) => {
                    if let (Some(lifecycle), EngineError::HostPortNotApplied { reason, .. }) =
                        (&lifecycle, &mut error)
                    {
                        reason.push_str("; ");
                        reason.push_str(lifecycle);
                    }
                    Self::initialization_failure(service_id, &service.name, error, prefix)
                }
                Err(error) => error,
            },
        }
    }

    /// Whether `failure` is the recreate guard saying the original container
    /// is not back in place as it was ([`RecreateGuardError::original_in_place`]
    /// false): the original may still be set aside, or a replacement that
    /// could not be removed may still hold its name or data. Nothing may
    /// start the original then.
    ///
    /// [`RecreateGuardError::original_in_place`]: crate::externalsvc::recreate_guard::RecreateGuardError::original_in_place
    fn original_not_back_in_place(failure: &ApplyFailure) -> bool {
        let error = match failure {
            ApplyFailure::Engine { error, .. } => error.as_ref(),
            ApplyFailure::Manager(ExternalServiceError::Engine { source, .. }) => source.as_ref(),
            // The replacement ran and the original is gone: handled
            // before anything would start it.
            ApplyFailure::Manager(_) | ApplyFailure::Committed { .. } => return false,
        };
        matches!(error, EngineError::RecreateGuard(guard) if !guard.original_in_place())
    }

    /// After [`ApplyFailure::Committed`]: the replacement runs, and the old
    /// container is gone, so nothing is rolled back. What is stored is made
    /// to match what runs instead: the host ports the replacement publishes
    /// (`live_ports`, or read from its container) are stored, with one
    /// retry, and the error says the update was applied
    /// ([`EngineError::AppliedButNotRecorded`]).
    async fn keep_committed_replacement(
        &self,
        service: &external_services::Model,
        container: &str,
        instance: Option<&dyn ExternalService>,
        live_ports: Option<BTreeMap<String, String>>,
        error: ExternalServiceError,
        lifecycle: Option<String>,
    ) -> ExternalServiceError {
        let service_id = service.id;
        let container = container.to_string();
        let live = match live_ports {
            Some(live) => Some(live),
            None => match instance {
                Some(instance) => self.published_ports_of(&container, instance).await,
                None => None,
            },
        };
        let mut stored = BTreeMap::new();
        if let Some(live) = live.filter(|live| !live.is_empty()) {
            for attempt in 1..=2 {
                match self.store_live_ports(service_id, &live).await {
                    Ok(()) => {
                        stored = live;
                        break;
                    }
                    Err(store_error) => warn!(
                        service_id,
                        attempt,
                        error = %store_error,
                        "Could not store the host ports the replaced container of service {} \
                         publishes",
                        service_id
                    ),
                }
            }
        }
        error!(
            service_id,
            container = %container,
            error = %error,
            "Service {} was replaced, but the update did not complete",
            service_id
        );
        let mut reason = error.to_string();
        if let Some(lifecycle) = lifecycle {
            reason.push_str("; ");
            reason.push_str(&lifecycle);
        }
        ExternalServiceError::Engine {
            service_id: Some(service_id),
            source: Box::new(EngineError::AppliedButNotRecorded {
                service: service.name.clone(),
                container,
                stored,
                reason,
            }),
        }
    }

    /// The error a failed apply reports, and the host ports a worker's
    /// create reported for its replacement.
    fn failure_error(
        service_id: i32,
        service_name: &str,
        failure: ApplyFailure,
    ) -> (ExternalServiceError, Option<BTreeMap<String, String>>) {
        match failure {
            ApplyFailure::Engine { error, prefix } => (
                Self::initialization_failure(service_id, service_name, *error, prefix),
                None,
            ),
            ApplyFailure::Manager(error) => (error, None),
            ApplyFailure::Committed { error, live_ports } => (*error, live_ports),
        }
    }

    /// What holds `container_name` now, on this host or on the service's
    /// worker, compared with `original`.
    pub(super) async fn live_after_failure(
        &self,
        service: &external_services::Model,
        original: Option<&OriginalContainer>,
        container_name: &str,
    ) -> LiveAfterFailure {
        let node_id = original
            .and_then(|original| original.node_id)
            .or(service.node_id);
        let container = match node_id {
            Some(node_id) => match self.get_remote_client(node_id).await {
                Ok(client) => client
                    .service_status(container_name)
                    .await
                    .map(|status| status.container_id.map(|id| (id, status.running)))
                    .map_err(|status_error| {
                        format!("the agent of node {node_id} did not report it: {status_error}")
                    }),
                Err(client_error) => Err(format!(
                    "the agent of node {node_id} cannot be reached: {client_error}"
                )),
            },
            None => match self.require_docker() {
                Err(docker_error) => Err(docker_error.to_string()),
                Ok(docker) => match docker
                    .inspect_container(
                        container_name,
                        None::<bollard::query_parameters::InspectContainerOptions>,
                    )
                    .await
                {
                    Ok(info) => match info.id.clone() {
                        Some(id) => Ok(Some((
                            id,
                            info.state
                                .as_ref()
                                .and_then(|state| state.running)
                                .unwrap_or(false),
                        ))),
                        None => Err("Docker reported it without an id".to_string()),
                    },
                    Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => Ok(None),
                    Err(inspect_error) => Err(inspect_error.to_string()),
                },
            },
        };
        LiveAfterFailure::from_container(original, container)
    }

    /// Bring a replacement that holds the service's name into the state the
    /// service was in: a service that was stopped has a running replacement
    /// stopped, and a service that was running whose replacement does not
    /// run is recorded `stopped`.
    ///
    /// A replacement that failed to initialize (`initialized` false: Garage
    /// without a quorum, a configuration upload that failed before its
    /// start, a readiness probe that timed out) of a running service is
    /// recorded `failed`, running or not: nothing confirmed it serves, the
    /// `running` the service had described the original, and `failed` is
    /// what makes the same edit apply again on retry instead of matching its
    /// image and ports. A stopped service stays `stopped`, its running
    /// replacement stopped, with [`UNFINISHED_REPLACEMENT`] beginning its
    /// message: the retry applies the edit again and leaves it stopped, where
    /// `failed` made the retry start it (#2555 review). Returns what to add
    /// to the error.
    async fn settle_replacement(
        &self,
        service: &external_services::Model,
        instance: Option<&dyn ExternalService>,
        container: &str,
        was_stopped: bool,
        running: bool,
        initialized: bool,
    ) -> Option<String> {
        if was_stopped && running {
            let stopped = match (service.node_id, instance) {
                (Some(node_id), _) => match self.get_remote_client(node_id).await {
                    Ok(client) => client
                        .stop_service(container)
                        .await
                        .map_err(|stop_error| stop_error.to_string()),
                    Err(client_error) => Err(client_error.to_string()),
                },
                (None, Some(instance)) => instance
                    .stop()
                    .await
                    .map_err(|stop_error| stop_error.to_string()),
                (None, None) => Err("there is no engine to stop it with".to_string()),
            };
            if let Err(reason) = stopped {
                return Some(
                    self.record_state(
                        service.id,
                        "failed",
                        &format!(
                            "it was stopped before the update, and its replacement container \
                             '{container}' runs and could not be stopped ({reason}); it is \
                             recorded failed"
                        ),
                    )
                    .await,
                );
            }
        }
        if !initialized {
            // The operator stopped it: it stays `stopped`, so a retry keeps
            // it stopped, and the message marks the update as unfinished, so
            // that retry applies it again ([`UNFINISHED_REPLACEMENT`]).
            // Recorded `failed`, the retry read the service as running and
            // started it (#2555 review).
            if was_stopped {
                return Some(
                    self.record_state(
                        service.id,
                        "stopped",
                        &format!(
                            "{UNFINISHED_REPLACEMENT}its replacement container '{container}' is \
                             not running, and the update failed before it finished \
                             initializing; the service stays stopped, and the same update \
                             applies it again"
                        ),
                    )
                    .await,
                );
            }
            let runs = if running { "runs" } else { "is not running" };
            return Some(
                self.record_state(
                    service.id,
                    "failed",
                    &format!(
                        "its replacement container '{container}' {runs}, but the update failed \
                         before it finished initializing; it is recorded failed until it is \
                         started or updated again"
                    ),
                )
                .await,
            );
        }
        if !was_stopped && !running {
            return Some(
                self.record_state(
                    service.id,
                    "stopped",
                    &format!(
                        "its replacement container '{container}' is not running; it is \
                         recorded stopped"
                    ),
                )
                .await,
            );
        }
        None
    }

    /// The host port `container` publishes for each of `instance`'s
    /// credentialed ports, by the parameter it is stored as. `None` when the
    /// container cannot be read or publishes none of them.
    async fn published_ports_of(
        &self,
        container: &str,
        instance: &dyn ExternalService,
    ) -> Option<BTreeMap<String, String>> {
        let docker = self.require_docker().ok()?;
        let info = docker
            .inspect_container(
                container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .ok()?;
        let ports: BTreeMap<String, String> = instance
            .credentialed_ports()
            .into_iter()
            .filter_map(|(container_port, parameter)| {
                crate::externalsvc::published_host_ports(&info, &container_port)
                    .first()
                    .map(|port| (parameter.to_string(), port.to_string()))
            })
            .collect();
        (!ports.is_empty()).then_some(ports)
    }

    /// Store `live` (host port parameter → port) over what is stored now;
    /// nothing is written when it is stored already.
    async fn store_live_ports(
        &self,
        service_id: i32,
        live: &BTreeMap<String, String>,
    ) -> Result<(), ExternalServiceError> {
        let mut current = self.get_service_parameters(service_id).await?;
        let mut changed = false;
        for (parameter, port) in live {
            let value = serde_json::Value::String(port.clone());
            if current.get(parameter) != Some(&value) {
                current.insert(parameter.clone(), value);
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let service = self.get_service(service_id).await?;
        let mut active: external_services::ActiveModel = service.into();
        active.config = sea_orm::Set(Some(self.encrypt_parameters(&current)?));
        active.updated_at = sea_orm::Set(Utc::now());
        self.persist_service_config(service_id, active).await?;
        info!(
            service_id,
            "Stored the host ports the replaced container of service {} publishes", service_id
        );
        Ok(())
    }

    /// What an update that saved its configuration and then failed
    /// (`failure`) leaves stored, and how it is reported. Before a container
    /// was stopped nothing was applied: the record `original` (as read
    /// before the update) is stored again, configuration `previous` and name
    /// included, and the update is reported as not saved. Should that store
    /// fail, or once a container was stopped, the update stays saved and is
    /// reported as committed, with an unapplied host port set back
    /// ([`Self::set_unapplied_ports_back`]) (#2555 review).
    pub(super) async fn settle_failed_update(
        &self,
        original: &external_services::Model,
        previous: &HashMap<String, serde_json::Value>,
        failure: SavedUpdateFailure,
    ) -> ServiceUpdateFailure {
        let service_id = original.id;
        match failure {
            SavedUpdateFailure::BeforeStop(error) => {
                match self.put_previous_record_back(original, previous).await {
                    Ok(()) => {
                        info!(
                            service_id,
                            error = %error,
                            "Stored the previous configuration of service {} again: its update \
                             failed before its container was stopped",
                            service_id
                        );
                        error.into()
                    }
                    Err(store_error) => {
                        error!(
                            service_id,
                            error = %store_error,
                            "Could not store the previous configuration of service {} again \
                             after its update failed before its container was stopped",
                            service_id
                        );
                        ServiceUpdateFailure::after_commit(error)
                    }
                }
            }
            SavedUpdateFailure::AfterStop(error) => ServiceUpdateFailure::after_commit(
                self.set_unapplied_ports_back(service_id, previous, error)
                    .await,
            ),
        }
    }

    /// Store the record `original` was before an update again over what
    /// the update saved: its configuration `previous`, and its name and slug
    /// when the update renamed it. The healthcheck overrides are published
    /// again under the name put back. Nothing is written when nothing
    /// differs.
    async fn put_previous_record_back(
        &self,
        original: &external_services::Model,
        previous: &HashMap<String, serde_json::Value>,
    ) -> Result<(), ExternalServiceError> {
        let service_id = original.id;
        let current = self.get_service(service_id).await?;
        let renamed = current.name != original.name;
        if !renamed && &self.get_service_parameters(service_id).await? == previous {
            return Ok(());
        }
        let mut active: external_services::ActiveModel = current.into();
        active.config = sea_orm::Set(Some(self.encrypt_parameters(previous)?));
        if renamed {
            active.name = sea_orm::Set(original.name.clone());
            active.slug = sea_orm::Set(original.slug.clone());
        }
        active.updated_at = sea_orm::Set(Utc::now());
        self.persist_service_config(service_id, active).await?;
        if renamed {
            if let Err(publish_error) = self.republish_healthcheck_overrides(service_id).await {
                warn!(
                    service_id,
                    error = %publish_error,
                    "Could not publish the healthcheck overrides of service {} under its \
                     previous name again",
                    service_id
                );
            }
        }
        Ok(())
    }

    /// Store `key` as `previous` has it (absent included) over what is
    /// stored now. `false` when they already match: nothing is written.
    async fn store_previous_parameter(
        &self,
        service_id: i32,
        previous: &HashMap<String, serde_json::Value>,
        key: &str,
    ) -> Result<bool, ExternalServiceError> {
        let mut current = self.get_service_parameters(service_id).await?;
        if current.get(key) == previous.get(key) {
            return Ok(false);
        }
        match previous.get(key) {
            Some(value) => current.insert(key.to_string(), value.clone()),
            None => current.remove(key),
        };
        let service = self.get_service(service_id).await?;
        let mut active: external_services::ActiveModel = service.into();
        active.config = sea_orm::Set(Some(self.encrypt_parameters(&current)?));
        active.updated_at = sea_orm::Set(Utc::now());
        self.persist_service_config(service_id, active).await?;
        Ok(true)
    }

    /// Store the environment overrides `previous` has again over what is
    /// stored now ([`Self::roll_back_failed_apply`]). Logged; `false` when
    /// nothing was written, or storing them failed and the edited ones are
    /// still stored.
    async fn put_previous_env_overrides_back(
        &self,
        service_id: i32,
        previous: &HashMap<String, serde_json::Value>,
    ) -> bool {
        match self
            .store_previous_parameter(
                service_id,
                previous,
                crate::env_overrides::ENV_OVERRIDES_PARAMETER,
            )
            .await
        {
            Ok(stored) => {
                if stored {
                    info!(
                        service_id,
                        "Stored the previous environment overrides of service {} again: its \
                         original container, which runs them, was put back",
                        service_id
                    );
                }
                stored
            }
            Err(store_error) => {
                error!(
                    service_id,
                    error = %store_error,
                    "Could not store the previous environment overrides of service {} again \
                     after its update failed",
                    service_id
                );
                false
            }
        }
    }

    /// Store the image `previous` names again over what is stored now, when
    /// they differ: the original container, which runs it, is the one put
    /// back. Logged; a failure leaves the edited image stored.
    /// Returns the image stored again (empty for the engine's default),
    /// or `None` when nothing was written.
    async fn put_previous_image_back(
        &self,
        service_id: i32,
        previous: &HashMap<String, serde_json::Value>,
    ) -> Option<String> {
        match self
            .store_previous_parameter(service_id, previous, "docker_image")
            .await
        {
            Ok(true) => {
                info!(
                    service_id,
                    "Stored the previous image of service {} again: its original container, \
                     which runs it, was put back",
                    service_id
                );
                Some(
                    previous
                        .get("docker_image")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )
            }
            Ok(false) => None,
            Err(store_error) => {
                error!(
                    service_id,
                    error = %store_error,
                    "Could not store the previous image of service {} again after its update \
                     failed",
                    service_id
                );
                None
            }
        }
    }

    /// Store the host ports of `previous` again over what is stored now, and
    /// say which.
    pub(super) async fn put_previous_ports_back(
        &self,
        service_id: i32,
        previous: &HashMap<String, serde_json::Value>,
    ) -> PortsPutBack {
        let current = match self.get_service_parameters(service_id).await {
            Ok(current) => current,
            Err(read_error) => {
                error!(
                    service_id,
                    error = %read_error,
                    "Could not read service {} to store its previous host ports again",
                    service_id
                );
                return PortsPutBack::Failed;
            }
        };
        let restored = parameter_strategies::ports_put_back(previous, &current);
        if restored.is_empty() {
            return PortsPutBack::NotEdited;
        }
        match self.store_ports_again(service_id, previous).await {
            Ok(()) => PortsPutBack::Restored(restored),
            Err(store_error) => {
                error!(
                    service_id,
                    error = %store_error,
                    "Could not store the previous host ports of service {} again after its update failed",
                    service_id
                );
                PortsPutBack::Failed
            }
        }
    }

    /// Start `original` again and check that the service answers on its
    /// stored ports. `None` when it does; otherwise the service's real state
    /// is recorded and what to add to the reported error is returned.
    ///
    /// On this host through Docker and [`Self::verify_endpoint`]; on a
    /// worker through its agent ([`Self::run_original_again_on_worker`]).
    async fn run_original_again(
        &self,
        service: &external_services::Model,
        service_type: ServiceType,
        original: &OriginalContainer,
    ) -> Option<String> {
        let service_id = service.id;
        if let Some(node_id) = original.node_id {
            return match self.get_remote_client(node_id).await {
                Ok(client) => {
                    self.run_original_again_on_worker(
                        &client,
                        node_id,
                        service,
                        service_type,
                        original,
                    )
                    .await
                }
                Err(client_error) => Some(
                    self.record_state_after_rollback(
                        service_id,
                        true,
                        &format!(
                            "the agent of node {node_id} that runs it cannot be reached to start \
                             it again: {client_error}"
                        ),
                    )
                    .await,
                ),
            };
        }
        let docker = match self.require_docker() {
            Ok(docker) => docker,
            Err(docker_error) => {
                return Some(
                    self.record_state_after_rollback(
                        service_id,
                        false,
                        &format!("Docker is not available to start it again: {docker_error}"),
                    )
                    .await,
                )
            }
        };
        let started = match docker
            .start_container(
                &original.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
        {
            Ok(())
            | Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(start_error) => Err(start_error.to_string()),
        };
        let check = match started {
            Ok(()) => match self.stored_endpoint(service_id).await {
                Ok((now, mut parameters)) => self
                    .verify_endpoint(&now, service_type, &mut parameters)
                    .await
                    .map(|_| ())
                    .map_err(|verify_error| verify_error.to_string()),
                Err(read_error) => Err(read_error),
            },
            Err(start_error) => Err(Self::not_started_again(original, &start_error)),
        };
        match check {
            Ok(()) => Self::running_again(service_id, original),
            Err(reason) => {
                let running = docker
                    .inspect_container(
                        &original.name,
                        None::<bollard::query_parameters::InspectContainerOptions>,
                    )
                    .await
                    .map(|info| {
                        info.state
                            .as_ref()
                            .and_then(|state| state.running)
                            .unwrap_or(false)
                    })
                    // Unknown is not "stopped": something may be serving.
                    .unwrap_or(true);
                Some(
                    self.record_state_after_rollback(service_id, running, &reason)
                        .await,
                )
            }
        }
    }

    /// [`Self::run_original_again`] for an original on worker `node_id`,
    /// through `client`, its agent: started with the agent's start route,
    /// confirmed by its endpoint check (`/agent/services/verify-endpoint`,
    /// [`Self::verify_on_worker`]), and, when that fails, recorded as the
    /// agent reports it.
    pub(super) async fn run_original_again_on_worker(
        &self,
        client: &crate::remote_service_client::RemoteServiceClient,
        node_id: i32,
        service: &external_services::Model,
        service_type: ServiceType,
        original: &OriginalContainer,
    ) -> Option<String> {
        let service_id = service.id;
        let check = match client.start_service(&original.name).await {
            Ok(()) => match self.stored_endpoint(service_id).await {
                Ok((now, parameters)) => {
                    if now.topology == "cluster" || !super::endpoint::dials_this_host(&parameters) {
                        Ok(())
                    } else {
                        let config = ServiceConfig {
                            name: now.name.clone(),
                            service_type,
                            version: now.version.clone(),
                            parameters,
                        };
                        self.verify_on_worker(client, node_id, &now, config)
                            .await
                            .map(|_| ())
                            .map_err(|verify_error| verify_error.to_string())
                    }
                }
                Err(read_error) => Err(read_error),
            },
            Err(start_error) => Err(Self::not_started_again(original, &start_error.to_string())),
        };
        match check {
            Ok(()) => Self::running_again(service_id, original),
            Err(reason) => {
                // Unknown is not "stopped": something may be serving.
                let running = client
                    .service_status(&original.name)
                    .await
                    .map(|status| status.running)
                    .unwrap_or(true);
                Some(
                    self.record_state_after_rollback(service_id, running, &reason)
                        .await,
                )
            }
        }
    }

    /// The service and the parameters stored for it now, to check it with.
    async fn stored_endpoint(
        &self,
        service_id: i32,
    ) -> Result<(external_services::Model, serde_json::Value), String> {
        let now = self
            .get_service(service_id)
            .await
            .map_err(|e| e.to_string())?;
        let parameters = self
            .get_service_parameters(service_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok((
            now,
            serde_json::Value::Object(parameters.into_iter().collect()),
        ))
    }

    fn not_started_again(original: &OriginalContainer, start_error: &str) -> String {
        format!(
            "its original container '{}' could not be started again: {start_error}",
            original.name
        )
    }

    fn running_again(service_id: i32, original: &OriginalContainer) -> Option<String> {
        info!(
            service_id,
            container = %original.name,
            "Started the original container of service {} again after its update failed",
            service_id
        );
        None
    }

    /// Record the state a service is really in after its original container
    /// could not be confirmed answering again: `failed` while something may
    /// be running, `stopped` otherwise. Returns what to add to the error.
    async fn record_state_after_rollback(
        &self,
        service_id: i32,
        may_be_running: bool,
        reason: &str,
    ) -> String {
        let status = if may_be_running { "failed" } else { "stopped" };
        let message = format!(
            "it was running before the update, and is not confirmed running again ({reason}); \
             it is recorded {status}"
        );
        self.record_state(service_id, status, &message).await
    }

    /// Record `status` for the service with `message` as its error, after a
    /// failed update. Returns `message`.
    pub(super) async fn record_state(
        &self,
        service_id: i32,
        status: &str,
        message: &str,
    ) -> String {
        let message = message.to_string();
        warn!(
            service_id,
            status,
            message = %message,
            "Recording service {} {} after its update failed",
            service_id,
            status
        );
        let written = external_services::Entity::update_many()
            .col_expr(
                external_services::Column::Status,
                sea_orm::sea_query::Expr::value(status),
            )
            .col_expr(
                external_services::Column::ErrorMessage,
                sea_orm::sea_query::Expr::value(Some(message.clone())),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(self.db.as_ref())
            .await;
        if let Err(db_error) = written {
            error!(
                service_id,
                error = %db_error,
                "Could not record service {} {} after its update failed",
                service_id,
                status
            );
        }
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::encrypted_service_model;
    use std::sync::Arc;

    const EDITED: u16 = 5599;
    const PREVIOUS: u16 = 5432;

    fn parameters(port: u16) -> serde_json::Value {
        serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "postgres",
            "username": "postgres",
            "password": "service-admin-password",
        })
    }

    /// The rows the rollback reads and writes, in order: the parameters
    /// stored with the edit (read to compare, then to store the ports
    /// again), the row saved and returned, then the service as it is stored
    /// again for the check that it answers.
    fn rollback_db() -> Arc<sea_orm::DatabaseConnection> {
        let edited = encrypted_service_model(7, parameters(EDITED));
        let restored = encrypted_service_model(7, parameters(PREVIOUS));
        Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![restored.clone()],
                    vec![restored.clone()],
                    vec![restored.clone()],
                    vec![restored.clone()],
                ])
                .append_exec_results([
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                ])
                .into_connection(),
        )
    }

    fn manager(
        db: Arc<sea_orm::DatabaseConnection>,
        fake: &temps_docker_capture::FakeDocker,
    ) -> ExternalServiceManager {
        ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        )
    }

    /// The original container, labelled as the service's, publishing the
    /// previous port while `running`.
    fn original_container(fake: &temps_docker_capture::FakeDocker, running: bool) {
        let published = if running {
            serde_json::json!([{ "HostIp": "127.0.0.1", "HostPort": PREVIOUS.to_string() }])
        } else {
            serde_json::json!([])
        };
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            200,
            serde_json::json!({
                "Id": "original-id",
                "Name": "/postgres-postgres-test",
                "Config": { "Labels": { "temps.service_name": "postgres-test" } },
                "State": { "Running": running },
                "NetworkSettings": { "Ports": { "5432/tcp": published } },
            }),
        );
    }

    fn original() -> Option<OriginalContainer> {
        Some(OriginalContainer {
            name: "postgres-postgres-test".to_string(),
            id: "original-id".to_string(),
            running: true,
            node_id: None,
        })
    }

    fn previous() -> HashMap<String, serde_json::Value> {
        serde_json::from_value(parameters(PREVIOUS)).expect("parameters")
    }

    /// Any engine error after the stop, not only an unapplied port (an
    /// inspection that failed, as Garage's did, or a Docker call).
    fn docker_failure() -> ApplyFailure {
        ApplyFailure::Engine {
            error: Box::new(EngineError::failed(
                "postgres-test",
                "inspecting container 'postgres-postgres-test' failed: daemon is busy",
            )),
            prefix: "",
        }
    }

    fn restored_ports(error: &ExternalServiceError) -> (BTreeMap<String, String>, String) {
        let ExternalServiceError::Engine { source, .. } = error else {
            panic!("expected an engine error, got {error:?}");
        };
        let EngineError::PortChangeRolledBack {
            restored, reason, ..
        } = source.as_ref()
        else {
            panic!("expected PortChangeRolledBack, got {source:?}");
        };
        (restored.clone(), reason.clone())
    }

    fn started_original(fake: &temps_docker_capture::FakeDocker) -> bool {
        fake.calls()
            .iter()
            .any(|call| call.to_string().contains("/containers/original-id/start"))
    }

    /// A fake worker agent: its start route answers `start_status`, its
    /// status route reports the container `running_after`, and its endpoint
    /// check confirms the container on the previous port. Every request's
    /// method and path is recorded.
    async fn worker_agent(
        start_status: axum::http::StatusCode,
        running_after: bool,
    ) -> (
        temps_entities::nodes::Model,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::http::{Method, StatusCode, Uri};
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let recorded = recorded.clone();
            async move {
                let path = uri.path().to_string();
                recorded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(format!("{method} {path}"));
                let ok = |data: serde_json::Value| {
                    serde_json::json!({ "success": true, "data": data, "error": null }).to_string()
                };
                if path.ends_with("/start") {
                    if start_status.is_success() {
                        return (StatusCode::OK, ok(serde_json::json!({ "started": true })));
                    }
                    return (
                        start_status,
                        serde_json::json!({
                            "success": false,
                            "error": "port is already allocated",
                        })
                        .to_string(),
                    );
                }
                if path == "/agent/services/verify-endpoint" {
                    return (
                        StatusCode::OK,
                        ok(serde_json::json!({
                            "container": "postgres-postgres-test",
                            "container_id": "worker-original",
                            "ports": [{ "container_port": "5432", "host_port": PREVIOUS }],
                        })),
                    );
                }
                if path.ends_with("/status") {
                    return (
                        StatusCode::OK,
                        ok(serde_json::json!({
                            "container_name": "postgres-postgres-test",
                            "container_id": "worker-original",
                            "running": running_after,
                            "health": null,
                        })),
                    );
                }
                (StatusCode::NOT_FOUND, "{}".to_string())
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake agent");
        let address = listener.local_addr().expect("its address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let mut node = crate::services::test_support::nodes_test_model(3);
        node.address = format!("http://{address}");
        node.token_encrypted = Some(
            temps_core::EncryptionService::new_from_password("service-parameter-reveal-test")
                .encrypt_string("node-token")
                .expect("encrypt the node token"),
        );
        // Its key, so requests carrying the service's credentials are sealed
        // to it (a plain-http node without one is refused them).
        let (_, public_key) =
            temps_core::worker_ingress::generate_ingress_key().expect("an ingress key");
        node.edge_public_key = Some(public_key);
        (node, seen)
    }

    /// The database a worker service's rollback reads: the edited service
    /// while its ports are put back, then (to start the original and have
    /// its agent confirm it) the node, the restored service, and the node
    /// again for the endpoint check and its data address.
    fn worker_rollback_db(
        node: &temps_entities::nodes::Model,
        starts: bool,
    ) -> Arc<sea_orm::DatabaseConnection> {
        worker_db(node, true, starts, true)
    }

    /// `ports`: the edited ports are put back first. `starts`: the original
    /// starts, so the service is read again and its node's data address
    /// looked up for the agent's endpoint check.
    fn worker_db(
        node: &temps_entities::nodes::Model,
        ports: bool,
        starts: bool,
        live_read: bool,
    ) -> Arc<sea_orm::DatabaseConnection> {
        let on_worker = |port| {
            let mut service = encrypted_service_model(7, parameters(port));
            service.node_id = Some(3);
            service
        };
        let (edited, restored) = (on_worker(EDITED), on_worker(PREVIOUS));
        let exec = || sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
        if live_read {
            // The agent's client, to read what holds the container's name.
            db = db.append_query_results([vec![node.clone()]]);
        }
        if ports {
            db = db
                .append_query_results([
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![restored.clone()],
                ])
                // The agent's client.
                .append_query_results([vec![node.clone()]]);
        }
        if starts {
            db = db
                .append_query_results([vec![restored.clone()], vec![restored.clone()]])
                .append_query_results([vec![node.clone()]]);
        }
        Arc::new(db.append_exec_results([exec(), exec()]).into_connection())
    }

    fn worker_original() -> Option<OriginalContainer> {
        Some(OriginalContainer {
            name: "postgres-postgres-test".to_string(),
            id: "worker-original".to_string(),
            running: true,
            node_id: Some(3),
        })
    }

    /// What the agent's create failing after the stop looks like.
    fn worker_create_failure() -> ApplyFailure {
        ApplyFailure::Manager(ExternalServiceError::InitializationFailed {
            id: 7,
            reason: "Remote agent create_service failed: port 5599 is already allocated"
                .to_string(),
        })
    }

    /// Review of #2555: an edit that failed on a worker after its container
    /// was stopped was not rolled back: a running service was left stopped.
    /// As on this host, its original is started again through the agent and
    /// confirmed by the agent's endpoint check (sealed: it carries the
    /// service's credentials), and nothing is recorded against it.
    #[tokio::test]
    async fn a_worker_services_original_is_started_and_confirmed_through_its_agent() {
        let (node, seen) = worker_agent(axum::http::StatusCode::OK, true).await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let db = worker_db(&node, false, true, false);
        let manager = manager(db.clone(), &fake);
        let mut service = encrypted_service_model(7, parameters(EDITED));
        service.node_id = Some(3);
        let client = crate::remote_service_client::RemoteServiceClient::new(
            node.address.clone(),
            "node-token".to_string(),
            node.name.clone(),
        )
        .expect("an agent client")
        // Sealed to the agent's key, as over its mTLS address.
        .with_sealing(temps_core::sealed_request::NodeSealing::Key(
            node.edge_public_key.clone().expect("the agent's key"),
        ));

        let lifecycle = manager
            .run_original_again_on_worker(
                &client,
                3,
                &service,
                ServiceType::Postgres,
                worker_original().as_ref().expect("an original"),
            )
            .await;

        assert_eq!(lifecycle, None, "confirmed running again");
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            seen.iter()
                .any(|r| r == "POST /agent/services/postgres-postgres-test/start"),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|r| r == "POST /agent/services/verify-endpoint"),
            "{seen:?}"
        );
        assert!(
            fake.calls().is_empty(),
            "nothing on this host: {:?}",
            fake.calls()
        );
        drop((manager, client));
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(!log.contains("UPDATE"), "nothing recorded: {log}");
    }

    /// The whole rollback of a worker service whose edit failed after the
    /// stop: its ports go back, its original is started through the agent,
    /// and, as its agent cannot confirm it here (this node is plain http, so
    /// the check's credentials are never sent), it is recorded `failed`
    /// while its agent reports it running, and the error says so.
    #[tokio::test]
    async fn a_worker_service_whose_update_failed_is_rolled_back_through_its_agent() {
        let (node, seen) = worker_agent(axum::http::StatusCode::OK, true).await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let db = worker_rollback_db(&node, true);
        let manager = manager(db.clone(), &fake);
        let mut service = encrypted_service_model(7, parameters(EDITED));
        service.node_id = Some(3);

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                worker_original(),
                Some(&previous()),
                None,
                "postgres-postgres-test",
                worker_create_failure(),
            )
            .await;

        let (restored, reason) = restored_ports(&error);
        assert_eq!(
            restored,
            BTreeMap::from([("port".to_string(), PREVIOUS.to_string())])
        );
        assert!(reason.contains("create_service failed"), "{reason}");
        assert!(
            reason.contains("did not confirm its container") && reason.contains("recorded failed"),
            "{reason}"
        );
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            seen.iter()
                .any(|r| r == "POST /agent/services/postgres-postgres-test/start"),
            "{seen:?}"
        );
        assert!(
            fake.calls().is_empty(),
            "nothing on this host: {:?}",
            fake.calls()
        );
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(log.contains("\"failed\""), "{log}");
    }

    /// Review of #2555: an environment override edit on a worker whose
    /// same-name create failed after the stop had its original started again
    /// unchanged, and the override kept stored. A worker's container cannot
    /// be read from here, so the identical retry found nothing to apply and
    /// answered 200. The previous overrides are stored again and the update
    /// reports them rolled back (409), so the retry is an edit again.
    #[tokio::test]
    async fn a_worker_services_unapplied_environment_overrides_are_rolled_back() {
        let (node, _seen) = worker_agent(axum::http::StatusCode::OK, true).await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let mut with_override = parameters(PREVIOUS);
        with_override["env"] = serde_json::json!({ "TZ": "UTC" });
        let mut edited = encrypted_service_model(7, with_override);
        edited.node_id = Some(3);
        let mut restored = encrypted_service_model(7, parameters(PREVIOUS));
        restored.node_id = Some(3);
        let exec = || sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // What holds the container's name, through the agent.
                .append_query_results([vec![node.clone()]])
                // The ports, unedited; then the overrides, stored again.
                .append_query_results([
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![edited.clone()],
                    vec![restored.clone()],
                ])
                // The original started again through its agent.
                .append_query_results([vec![node.clone()]])
                .append_query_results([vec![restored.clone()], vec![restored.clone()]])
                .append_query_results([vec![node.clone()]])
                .append_exec_results([exec(), exec(), exec(), exec()])
                .into_connection(),
        );
        let manager = manager(db.clone(), &fake);

        let error = manager
            .roll_back_failed_apply(
                &edited,
                ServiceType::Postgres,
                false,
                worker_original(),
                Some(&previous()),
                None,
                "postgres-postgres-test",
                worker_create_failure(),
            )
            .await;

        let ExternalServiceError::Engine { source, .. } = &error else {
            panic!("expected an engine error, got {error:?}");
        };
        let EngineError::EnvOverridesRolledBack { reason, .. } = source.as_ref() else {
            panic!("expected EnvOverridesRolledBack, got {source:?}");
        };
        assert!(reason.contains("create_service failed"), "{reason}");
        let problem =
            crate::handlers::handlers::external_service_problem(&error, "generic".to_string());
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        assert_eq!(
            ServiceUpdateFailure::after_commit(error)
                .committed_outcome()
                .as_deref(),
            Some(
                "edited environment overrides rolled back after the update failed; the \
                 previous overrides are stored again"
            ),
            "the audit names the rollback, never what failed"
        );
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(
            log.contains("\\\"config\\\" = $2 WHERE"),
            "the previous overrides were stored: {log}"
        );
    }

    /// When the worker cannot start the original again, the service is
    /// recorded as its agent reports it (`stopped`), and the error says so.
    #[tokio::test]
    async fn a_worker_service_whose_original_does_not_start_again_is_recorded_stopped() {
        let (node, seen) = worker_agent(axum::http::StatusCode::CONFLICT, false).await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let db = worker_db(&node, true, false, true);
        let manager = manager(db.clone(), &fake);
        let mut service = encrypted_service_model(7, parameters(EDITED));
        service.node_id = Some(3);

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                worker_original(),
                Some(&previous()),
                None,
                "postgres-postgres-test",
                worker_create_failure(),
            )
            .await;

        let (_, reason) = restored_ports(&error);
        assert!(
            reason.contains("could not be started again") && reason.contains("recorded stopped"),
            "{reason}"
        );
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            !seen.iter().any(|r| r.ends_with("/verify-endpoint")),
            "nothing to confirm: {seen:?}"
        );
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(log.contains("\"stopped\""), "{log}");
    }

    /// Review of #2555: an update of a running service failed after the
    /// manager stopped its container (an inspection error, not an
    /// unapplied port), and returned early: the service stayed stopped
    /// while it was recorded running, and the edited port stayed stored.
    /// Its original is started again and confirmed on the previous port,
    /// which is stored again and named in the error.
    #[tokio::test]
    async fn a_running_service_whose_update_failed_runs_its_original_again_on_the_previous_port() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        original_container(&fake, true);
        fake.respond(
            temps_docker_capture::Method::POST,
            "/containers/original-id/start",
            204,
            serde_json::json!({}),
        );
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let service = encrypted_service_model(7, parameters(EDITED));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                docker_failure(),
            )
            .await;

        let (restored, reason) = restored_ports(&error);
        assert_eq!(
            restored,
            BTreeMap::from([("port".to_string(), PREVIOUS.to_string())])
        );
        assert!(reason.contains("daemon is busy"), "{reason}");
        assert!(
            !reason.contains("not confirmed running"),
            "it answers again: {reason}"
        );
        assert!(started_original(&fake), "calls: {:?}", fake.calls());
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(
            !log.contains("\"stopped\"") && !log.contains("\"failed\""),
            "a service running again keeps its status: {log}"
        );
    }

    /// Review of #2555: a failure to store what `init` returned was always
    /// classified as committed, as if the container had been replaced. An
    /// engine whose `init` only loads its configuration (MongoDB) replaced
    /// nothing: the error reported a replacement that never ran, and the
    /// stopped original stayed stopped while recorded running. What holds
    /// the container's name decides: the original is still there, so it is
    /// rolled back like any other failure.
    #[tokio::test]
    async fn a_failure_after_init_with_the_original_still_in_place_is_rolled_back() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        original_container(&fake, true);
        fake.respond(
            temps_docker_capture::Method::POST,
            "/containers/original-id/start",
            204,
            serde_json::json!({}),
        );
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let service = encrypted_service_model(7, parameters(EDITED));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                ApplyFailure::Committed {
                    error: Box::new(ExternalServiceError::DatabaseError {
                        reason: "connection reset while storing inferred parameters".to_string(),
                    }),
                    live_ports: None,
                },
            )
            .await;

        let (restored, reason) = restored_ports(&error);
        assert_eq!(
            restored,
            BTreeMap::from([("port".to_string(), PREVIOUS.to_string())])
        );
        assert!(reason.contains("connection reset"), "{reason}");
        assert!(
            started_original(&fake),
            "the original is started again: {:?}",
            fake.calls()
        );
    }

    /// Review of #2555: a `start` that failed after the engine completed a
    /// replacement was classified as before the replacement: the previous
    /// port was stored again and a container id that no longer exists was
    /// started, while the replacement served on the edited port. A
    /// replacement holds the name, so the change is live: its port stays
    /// stored, the original is never started, and the error says the update
    /// was applied.
    #[tokio::test]
    async fn a_start_failure_after_a_completed_replacement_keeps_the_replacement() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            200,
            serde_json::json!({
                "Id": "replacement-id",
                "Name": "/postgres-postgres-test",
                "Config": { "Labels": { "temps.service_name": "postgres-test" } },
                "State": { "Running": true },
                "NetworkSettings": { "Ports": { "5432/tcp": [
                    { "HostIp": "127.0.0.1", "HostPort": EDITED.to_string() }
                ] } },
            }),
        );
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let service = encrypted_service_model(7, parameters(EDITED));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                ApplyFailure::Engine {
                    error: Box::new(EngineError::failed(
                        "postgres-test",
                        "the readiness probe timed out",
                    )),
                    prefix: "Failed to start service: ",
                },
            )
            .await;

        let ExternalServiceError::Engine { source, .. } = &error else {
            panic!("expected an engine error, got {error:?}");
        };
        let EngineError::AppliedButNotRecorded { stored, reason, .. } = source.as_ref() else {
            panic!("expected AppliedButNotRecorded, got {source:?}");
        };
        assert_eq!(
            stored,
            &BTreeMap::from([("port".to_string(), EDITED.to_string())]),
            "the port the replacement publishes stays stored"
        );
        assert!(reason.contains("readiness probe"), "{reason}");
        assert!(
            !started_original(&fake),
            "the original is gone and never started: {:?}",
            fake.calls()
        );
        drop(manager);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the connection is still shared"))
            .into_transaction_log();
        let writes: Vec<String> = log
            .iter()
            .map(|statement| format!("{statement:?}"))
            .filter(|statement| statement.contains("sql: \"UPDATE"))
            .collect();
        // Review of #2555: the replacement runs but never initialized, so
        // the `running` the original had is not kept; only the state is
        // written, never the previous port.
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert!(
            writes[0].contains("\"failed\""),
            "recorded failed: {writes:?}"
        );
        assert!(!writes[0].contains("\"config\""), "{writes:?}");
    }

    /// Review of #2555: a port and image edit whose apply failed stored both
    /// as they were, but its 409 named only the port, so the console kept
    /// the image it sent as saved and a retry dropped it. The error names
    /// the image stored again with the ports.
    #[tokio::test]
    async fn a_rolled_back_port_and_image_edit_names_both() {
        let with_image = |port: u16, image: &str| {
            let mut value = parameters(port);
            value["docker_image"] = serde_json::json!(image);
            value
        };
        let saved = encrypted_service_model(7, with_image(EDITED, "postgres:99-missing"));
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(std::iter::repeat_n(vec![saved.clone()], 12))
                .append_exec_results(std::iter::repeat_n(
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    6,
                ))
                .into_connection(),
        );
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        original_container(&fake, false);
        let manager = manager(db, &fake);
        let mut service = saved.clone();
        service.status = "stopped".to_string();
        let previous: HashMap<String, serde_json::Value> =
            serde_json::from_value(with_image(PREVIOUS, "postgres:18-alpine")).expect("parameters");

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                true,
                original(),
                Some(&previous),
                None,
                "postgres-postgres-test",
                docker_failure(),
            )
            .await;

        let ExternalServiceError::Engine { source, .. } = &error else {
            panic!("expected an engine error, got {error:?}");
        };
        let EngineError::PortChangeRolledBack {
            restored,
            restored_image,
            ..
        } = source.as_ref()
        else {
            panic!("expected PortChangeRolledBack, got {source:?}");
        };
        assert_eq!(
            restored,
            &BTreeMap::from([("port".to_string(), PREVIOUS.to_string())])
        );
        assert_eq!(restored_image.as_deref(), Some("postgres:18-alpine"));
        let body =
            serde_json::to_value(&temps_core::problemdetails::Problem::from(source.as_ref()).body)
                .expect("a problem body");
        assert_eq!(
            body["restored_parameters"]["docker_image"],
            "postgres:18-alpine"
        );
    }

    /// Review of #2555: a Garage replacement created with the new image
    /// whose configuration upload failed before its start was kept and
    /// recorded `stopped`, as an operator's stop is. An identical retry then
    /// matched its image and ports and answered 200 with an unconfigured,
    /// stopped service. A replacement that never initialized is recorded
    /// `failed`, which an identical retry applies again.
    #[tokio::test]
    async fn a_replacement_that_never_initialized_is_recorded_failed() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            200,
            serde_json::json!({
                "Id": "replacement-id",
                "Name": "/postgres-postgres-test",
                "Config": { "Labels": { "temps.service_name": "postgres-test" } },
                "State": { "Running": false, "Status": "created" },
                "NetworkSettings": { "Ports": {} },
            }),
        );
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let service = encrypted_service_model(7, parameters(EDITED));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                ApplyFailure::Engine {
                    error: Box::new(EngineError::failed(
                        "postgres-test",
                        "uploading its configuration failed",
                    )),
                    prefix: "",
                },
            )
            .await;

        assert!(!started_original(&fake), "{:?}", fake.calls());
        drop(manager);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the connection is still shared"))
            .into_transaction_log();
        let states: Vec<String> = log
            .iter()
            .map(|statement| format!("{statement:?}"))
            .filter(|statement| {
                statement.contains("sql: \"UPDATE")
                    && ["Some(\"failed\")", "Some(\"stopped\")", "Some(\"running\")"]
                        .iter()
                        .any(|status| statement.contains(status))
            })
            .collect();
        assert_eq!(states.len(), 1, "{states:?}");
        assert!(
            states[0].contains("Some(\"failed\")"),
            "not the operator's stopped: {states:?}"
        );

        // The retry of the same edit finds it to apply.
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let drift_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let retried = self::manager(drift_db, &fake);
        let mut failed = service.clone();
        failed.status = "failed".to_string();
        let stored: HashMap<String, serde_json::Value> =
            serde_json::from_value(parameters(EDITED)).expect("parameters");
        assert!(retried
            .unapplied_drift(&failed, &stored)
            .await
            .expect("read")
            .is_some());
    }

    /// Review of #2555: the same failure for a service the operator had
    /// stopped recorded it `failed`. The identical retry then read it as
    /// running (`was_stopped` is `status == "stopped"`), applied the edit and
    /// started it. It stays `stopped`, its message marking the update
    /// unfinished, which the retry applies again and leaves stopped.
    #[tokio::test]
    async fn a_stopped_service_whose_replacement_never_initialized_stays_stopped() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            200,
            serde_json::json!({
                "Id": "replacement-id",
                "Name": "/postgres-postgres-test",
                "Config": { "Labels": { "temps.service_name": "postgres-test" } },
                "State": { "Running": false, "Status": "created" },
                "NetworkSettings": { "Ports": {} },
            }),
        );
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let mut service = encrypted_service_model(7, parameters(EDITED));
        service.status = "stopped".to_string();
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                true,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                ApplyFailure::Engine {
                    error: Box::new(EngineError::failed(
                        "postgres-test",
                        "uploading its configuration failed",
                    )),
                    prefix: "",
                },
            )
            .await;

        assert!(!started_original(&fake), "{:?}", fake.calls());
        drop(manager);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the connection is still shared"))
            .into_transaction_log();
        let states: Vec<String> = log
            .iter()
            .map(|statement| format!("{statement:?}"))
            .filter(|statement| {
                statement.contains("sql: \"UPDATE")
                    && ["Some(\"failed\")", "Some(\"stopped\")", "Some(\"running\")"]
                        .iter()
                        .any(|status| statement.contains(status))
            })
            .collect();
        assert_eq!(states.len(), 1, "{states:?}");
        assert!(
            states[0].contains("Some(\"stopped\")") && states[0].contains(UNFINISHED_REPLACEMENT),
            "the operator's stop is kept, and the update marked unfinished: {states:?}"
        );

        // The retry of the same edit finds it to apply, as a stopped service.
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let drift_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let retried = self::manager(drift_db, &fake);
        let mut unfinished = service.clone();
        unfinished.error_message = Some(format!(
            "{UNFINISHED_REPLACEMENT}its replacement container 'postgres-postgres-test' is not \
             running"
        ));
        let stored: HashMap<String, serde_json::Value> =
            serde_json::from_value(parameters(EDITED)).expect("parameters");
        assert!(retried
            .unapplied_drift(&unfinished, &stored)
            .await
            .expect("read")
            .is_some());
        // An operator's stop with no unfinished update is no drift by
        // itself: its container is read instead (absent here).
        let mut stopped = service.clone();
        stopped.error_message = Some("an earlier failure".to_string());
        assert!(retried
            .unapplied_drift(&stopped, &stored)
            .await
            .expect("read")
            .is_none());
    }

    /// When nothing holds the container's name after the failure, there is
    /// nothing to start or to roll back to: the edit stays stored (the next
    /// start creates the container from it), the service that was running
    /// is recorded stopped, and the original is never started (#2555
    /// review).
    #[tokio::test]
    async fn a_failure_that_left_no_container_records_the_service_stopped() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let service = encrypted_service_model(7, parameters(EDITED));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                docker_failure(),
            )
            .await;

        assert!(error.to_string().contains("daemon is busy"), "{error}");
        assert!(!started_original(&fake), "{:?}", fake.calls());
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(log.contains("\"stopped\""), "recorded stopped: {log}");
        assert!(log.contains("no longer exists"), "{log}");
    }

    /// When the original cannot be started again, the service is recorded
    /// as it really is (`stopped`), never left `running`, and the error
    /// says so.
    #[tokio::test]
    async fn a_service_whose_original_does_not_start_again_is_recorded_stopped() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        original_container(&fake, false);
        fake.respond(
            temps_docker_capture::Method::POST,
            "/containers/original-id/start",
            500,
            serde_json::json!({ "message": "port is already allocated" }),
        );
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let service = encrypted_service_model(7, parameters(EDITED));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                docker_failure(),
            )
            .await;

        let (_, reason) = restored_ports(&error);
        assert!(
            reason.contains("could not be started again") && reason.contains("recorded stopped"),
            "{reason}"
        );
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(log.contains("\"stopped\""), "{log}");
    }

    /// The recreate guard could not remove a failed replacement, so it left
    /// the original stopped and said it is not back in place.
    fn replacement_not_removed() -> ApplyFailure {
        ApplyFailure::Engine {
            error: Box::new(EngineError::from(
                crate::externalsvc::recreate_guard::RecreateGuardError::SetAside {
                    service: "postgres-test".to_string(),
                    container: "postgres-postgres-test".to_string(),
                    operation: "applying its edited host port".to_string(),
                    reason: "removing the replacement failed: daemon is busy".to_string(),
                    restored: String::new(),
                    original_in_place: false,
                },
            )),
            prefix: "",
        }
    }

    /// Review of #2555: when the guard could not remove a failed
    /// replacement (`original_in_place: false`), the rollback still started
    /// the original by ID, so two servers could run on one data volume on
    /// different host ports. The original stays stopped, the service is
    /// recorded `failed`, and the error says why; the ports still go back.
    #[tokio::test]
    async fn an_original_the_guard_did_not_put_back_is_never_started_again() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        original_container(&fake, false);
        fake.respond(
            temps_docker_capture::Method::POST,
            "/containers/original-id/start",
            204,
            serde_json::json!({}),
        );
        let db = rollback_db();
        let manager = manager(db.clone(), &fake);
        let service = encrypted_service_model(7, parameters(EDITED));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                false,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                replacement_not_removed(),
            )
            .await;

        let (restored, reason) = restored_ports(&error);
        assert_eq!(
            restored,
            BTreeMap::from([("port".to_string(), PREVIOUS.to_string())])
        );
        assert!(
            reason.contains("was not started again") && reason.contains("recorded failed"),
            "{reason}"
        );
        assert!(!started_original(&fake), "calls: {:?}", fake.calls());
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(log.contains("\"failed\""), "{log}");

        // A guard error that put the original back does not stop the
        // rollback from running it again.
        let in_place = ApplyFailure::Engine {
            error: Box::new(EngineError::from(
                crate::externalsvc::recreate_guard::RecreateGuardError::SetAside {
                    service: "postgres-test".to_string(),
                    container: "postgres-postgres-test".to_string(),
                    operation: "applying its edited host port".to_string(),
                    reason: "renaming failed".to_string(),
                    restored: String::new(),
                    original_in_place: true,
                },
            )),
            prefix: "",
        };
        assert!(!ExternalServiceManager::original_not_back_in_place(
            &in_place
        ));
        assert!(ExternalServiceManager::original_not_back_in_place(
            &replacement_not_removed()
        ));
        assert!(!ExternalServiceManager::original_not_back_in_place(
            &docker_failure()
        ));
    }

    /// A service that was stopped before the update is never started by
    /// the rollback; its ports go back all the same.
    #[tokio::test]
    async fn a_stopped_service_is_not_started_by_the_rollback() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        original_container(&fake, false);
        let manager = manager(rollback_db(), &fake);
        let mut service = encrypted_service_model(7, parameters(EDITED));
        service.status = "stopped".to_string();
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Postgres,
                true,
                original(),
                Some(&previous()),
                Some(&instance),
                "postgres-postgres-test",
                docker_failure(),
            )
            .await;

        restored_ports(&error);
        assert!(!started_original(&fake), "calls: {:?}", fake.calls());
    }

    /// Review of #2555: a Garage image edit to a tag that does not exist
    /// stopped the container, failed, and recovery put back only the
    /// ports: the new tag stayed stored while the original ran the old
    /// image, so an identical retry was answered 200. The original runs its
    /// own image, so the previous one is stored again with it; an update
    /// that did not edit the image writes nothing for it.
    #[tokio::test]
    async fn a_failed_image_edit_stores_the_previous_image_again() {
        let with_image = |image: &str| {
            let mut value = parameters(PREVIOUS);
            value["docker_image"] = serde_json::json!(image);
            value
        };
        let rollback = |saved: &str| {
            let saved = encrypted_service_model(7, with_image(saved));
            Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results(std::iter::repeat_n(vec![saved], 8))
                    .append_exec_results(std::iter::repeat_n(
                        sea_orm::MockExecResult {
                            last_insert_id: 0,
                            rows_affected: 1,
                        },
                        4,
                    ))
                    .into_connection(),
            )
        };
        let previous: HashMap<String, serde_json::Value> =
            serde_json::from_value(with_image("postgres:18-alpine")).expect("parameters");
        let encryption =
            temps_core::EncryptionService::new_from_password("service-parameter-reveal-test");

        for (saved, image_written) in [("postgres:99-missing", true), ("postgres:18-alpine", false)]
        {
            let fake = temps_docker_capture::FakeDocker::start()
                .await
                .expect("start the fake Docker API");
            original_container(&fake, false);
            let db = rollback(saved);
            let manager = manager(db.clone(), &fake);
            let mut service = encrypted_service_model(7, with_image(saved));
            service.status = "stopped".to_string();

            manager
                .roll_back_failed_apply(
                    &service,
                    ServiceType::Postgres,
                    true,
                    original(),
                    Some(&previous),
                    None,
                    "postgres-postgres-test",
                    docker_failure(),
                )
                .await;

            drop(manager);
            let log = Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log();
            let stored_images: Vec<String> = log
                .iter()
                .flat_map(|transaction| transaction.statements().to_vec())
                .filter(|statement| statement.sql.starts_with("UPDATE"))
                .flat_map(|statement| statement.values.map(|values| values.0).unwrap_or_default())
                .filter_map(|value| match value {
                    sea_orm::Value::String(Some(text)) => encryption.decrypt_string(&text).ok(),
                    _ => None,
                })
                .filter_map(|config| {
                    serde_json::from_str::<serde_json::Value>(&config)
                        .ok()?
                        .get("docker_image")?
                        .as_str()
                        .map(str::to_string)
                })
                .collect();
            if image_written {
                assert_eq!(
                    stored_images,
                    vec!["postgres:18-alpine".to_string()],
                    "{saved}"
                );
            } else {
                assert!(stored_images.is_empty(), "{saved}: {stored_images:?}");
            }
        }
    }

    /// Review of #2555: once the engine's `init` replaced the container (the
    /// new one confirmed, the old one removed), a later failure, here
    /// storing what `init` inferred, rolled the ports back to the previous
    /// ones and tried to start an original that no longer exists. The
    /// replacement runs on the edited port, so that port stays stored, the
    /// original is not started, and the error says the update was applied.
    #[tokio::test]
    async fn a_failure_after_a_committed_redis_replacement_keeps_the_new_port() {
        const NEW: u16 = 6390;
        const OLD: u16 = 6379;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let redis_parameters = |port: u16| {
            serde_json::json!({
                "host": "localhost",
                "port": port.to_string(),
                "password": "redis-admin-password",
            })
        };
        let mut service = encrypted_service_model(7, redis_parameters(NEW));
        service.name = "cache".to_string();
        service.service_type = "redis".to_string();
        let instance = crate::externalsvc::redis::RedisService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );
        let container = instance.get_docker_container_name();
        // The replacement, publishing the edited port.
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{container}/json"),
            200,
            serde_json::json!({
                "Id": "replacement-id",
                "Name": format!("/{container}"),
                "Config": { "Labels": { "temps.service_name": "cache" } },
                "State": { "Running": true },
                "NetworkSettings": { "Ports": {
                    "6379/tcp": [{ "HostIp": "127.0.0.1", "HostPort": NEW.to_string() }]
                } },
            }),
        );
        // What is stored after the update: the edited port.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service.clone()], vec![service.clone()]])
                .into_connection(),
        );
        let manager = manager(db.clone(), &fake);
        let previous: HashMap<String, serde_json::Value> =
            serde_json::from_value(redis_parameters(OLD)).expect("parameters");
        let original = Some(OriginalContainer {
            name: container.clone(),
            id: "original-id".to_string(),
            running: true,
            node_id: None,
        });

        let error = manager
            .roll_back_failed_apply(
                &service,
                ServiceType::Redis,
                false,
                original,
                Some(&previous),
                Some(&instance),
                &container,
                ApplyFailure::Committed {
                    error: Box::new(ExternalServiceError::DatabaseError {
                        reason: "connection reset while storing inferred parameters".to_string(),
                    }),
                    live_ports: None,
                },
            )
            .await;

        let ExternalServiceError::Engine { source, .. } = &error else {
            panic!("expected an engine error, got {error:?}");
        };
        let EngineError::AppliedButNotRecorded { stored, reason, .. } = source.as_ref() else {
            panic!("expected AppliedButNotRecorded, got {source:?}");
        };
        assert_eq!(
            stored,
            &BTreeMap::from([("port".to_string(), NEW.to_string())])
        );
        assert!(reason.contains("connection reset"), "{reason}");
        assert!(
            !started_original(&fake),
            "the original is gone and is not started: {:?}",
            fake.calls()
        );
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(
            !log.contains("UPDATE"),
            "the edited port is already stored and the old one is not put back: {log}"
        );
    }

    /// Review of #2555: an original that could not be read (an inspection
    /// error, not a 404) was treated as absent, and the apply went on to stop
    /// it. Only Docker's 404 is absent; anything else is unavailable, and
    /// refuses before anything is stopped.
    #[tokio::test]
    async fn only_a_missing_container_is_absent_and_an_unreadable_one_refuses() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = manager(rollback_db(), &fake);
        let service = encrypted_service_model(7, parameters(PREVIOUS));
        let instance = crate::externalsvc::postgres::PostgresService::new(
            service.name.clone(),
            Arc::new(fake.docker()),
        );
        let config = ServiceConfig {
            name: service.name.clone(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: parameters(PREVIOUS),
        };

        // Nothing answers the inspection: Docker's 404.
        let absent = manager.original_before_apply(&config, &instance).await;
        assert_eq!(absent, OriginalSnapshot::Absent);
        absent
            .ensure_known(7, &service.name)
            .expect("a missing container lets the apply go on");

        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            500,
            serde_json::json!({ "message": "daemon is busy" }),
        );
        let unavailable = manager.original_before_apply(&config, &instance).await;
        assert!(
            matches!(&unavailable, OriginalSnapshot::Unavailable { reason, .. } if reason.contains("daemon is busy")),
            "{unavailable:?}"
        );
        let refused = unavailable
            .ensure_known(7, &service.name)
            .expect_err("an unreadable original refuses");
        assert!(
            matches!(&refused, ExternalServiceError::UpdateRefused { id: 7, reason } if reason.contains("Nothing was stopped or saved")),
            "{refused:?}"
        );
    }

    /// A fake agent whose status route answers `status` with `body`.
    async fn status_agent(
        status: axum::http::StatusCode,
        body: serde_json::Value,
    ) -> crate::remote_service_client::RemoteServiceClient {
        let app = axum::Router::new().fallback(move || {
            let body = body.clone();
            async move { (status, body.to_string()) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake agent");
        let address = listener.local_addr().expect("its address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        crate::remote_service_client::RemoteServiceClient::new(
            format!("http://{address}"),
            "node-token".to_string(),
            "worker-3".to_string(),
        )
        .expect("an agent client")
    }

    /// Review of #2555: a worker's status read that timed out (504) was
    /// taken as "no container", and the apply stopped it. Only the agent's
    /// answer without a container is absent.
    #[tokio::test]
    async fn a_worker_status_that_cannot_be_read_is_unavailable_not_absent() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = manager(rollback_db(), &fake);

        let timed_out = status_agent(
            axum::http::StatusCode::GATEWAY_TIMEOUT,
            serde_json::json!({ "success": false, "data": null, "error": "status read timed out" }),
        )
        .await;
        let snapshot = manager
            .original_on_worker(&timed_out, 3, "postgres-postgres-test")
            .await;
        assert!(
            matches!(&snapshot, OriginalSnapshot::Unavailable { container, .. } if container == "postgres-postgres-test"),
            "{snapshot:?}"
        );
        assert!(snapshot.ensure_known(7, "postgres-test").is_err());

        let missing = status_agent(
            axum::http::StatusCode::OK,
            serde_json::json!({ "success": true, "error": null, "data": {
                "container_name": "postgres-postgres-test",
                "container_id": null,
                "running": false,
                "health": null,
            } }),
        )
        .await;
        assert_eq!(
            manager
                .original_on_worker(&missing, 3, "postgres-postgres-test")
                .await,
            OriginalSnapshot::Absent
        );
    }

    /// Review of #2555: Garage's inspection failure left both its edited
    /// ports stored. Every host port an update edited is put back.
    #[test]
    fn every_edited_host_port_is_put_back() {
        let before: HashMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({
                "port": "3900",
                "admin_port": "3903",
                "region": "garage",
            }))
            .expect("parameters");
        let current: HashMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({
                "port": "3910",
                "admin_port": "3913",
                "region": "edited",
            }))
            .expect("parameters");
        assert_eq!(
            parameter_strategies::ports_put_back(&before, &current),
            BTreeMap::from([
                ("admin_port".to_string(), "3903".to_string()),
                ("port".to_string(), "3900".to_string()),
            ])
        );
        assert!(parameter_strategies::ports_put_back(&before, &before).is_empty());
    }
}
