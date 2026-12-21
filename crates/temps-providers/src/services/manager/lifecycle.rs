// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Service initialization, start and stop.

use crate::externalsvc::{ExternalService, ServiceConfig, ServiceType};
use crate::services::*;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};
use std::collections::HashMap;
use temps_entities::external_services;
use tracing::{error, info, warn};

/// Secrets a local engine's `init` generates when the request has none, and
/// a worker cannot: its agent creates the container from the request alone.
/// Generated here, before the create, and stored like the local engine's.
/// Redis is the one engine whose strategy leaves its password to `init`; a
/// worker Redis without one ran without `requirepass`, and provisioning a
/// linked app then authenticated with a password the server never had.
pub(crate) fn remote_generated_secrets(
    service_type: &ServiceType,
    parameters: &HashMap<String, String>,
) -> Vec<(&'static str, String)> {
    let missing = |key: &str| parameters.get(key).is_none_or(|value| value.is_empty());
    match service_type {
        ServiceType::Redis | ServiceType::Kv if missing("password") => {
            use rand::{distr::Alphanumeric, RngExt};
            let password: String = rand::rng()
                .sample_iter(&Alphanumeric)
                .take(16)
                .map(char::from)
                .collect();
            vec![("password", password)]
        }
        _ => Vec::new(),
    }
}

/// Proof that the caller holds the service's TLS lock
/// ([`ExternalServiceManager::service_tls_locks`]).
pub(super) type TlsLockHeld<'a> = tokio::sync::MutexGuard<'a, ()>;

/// How [`ExternalServiceManager::keep_stopped_after_apply`] reaches the
/// container it stops again.
enum StopAfterApply<'a> {
    Local(&'a dyn ExternalService),
    Worker(&'a crate::remote_service_client::RemoteServiceClient),
}

impl ExternalServiceManager {
    /// [`remote_generated_secrets`]: what a worker create adds to a
    /// service's parameters and stores, because the node's engine cannot.
    pub fn worker_generated_secrets(
        service_type: &ServiceType,
        parameters: &HashMap<String, String>,
    ) -> Vec<(&'static str, String)> {
        remote_generated_secrets(service_type, parameters)
    }

    /// (Re)create and start a service's container from its stored
    /// configuration, holding the service's TLS lock: the TLS mode and
    /// certificate it reads cannot change until the container serves them
    /// (ADR 093).
    pub(super) async fn initialize_service(
        &self,
        service_id: i32,
    ) -> Result<(), ExternalServiceError> {
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        self.initialize_service_holding(service_id, &held).await
    }

    /// [`Self::initialize_service`] for a caller that already holds the
    /// service's TLS lock (a TLS mode change, a start).
    pub(super) async fn initialize_service_holding(
        &self,
        service_id: i32,
        held: &TlsLockHeld<'_>,
    ) -> Result<(), ExternalServiceError> {
        let mut reached_stop = false;
        self.initialize_service_reverting(service_id, held, None, None, &mut reached_stop)
            .await
    }

    /// [`Self::initialize_service_holding`] after an update saved new
    /// parameters over `previous` (as read before the update). A failure
    /// after the container was stopped is rolled back
    /// ([`Self::roll_back_failed_apply`]): the host ports go back to
    /// `previous`, and the service back to the state it was in.
    ///
    /// `snapshot` is the service's container as an update read it before
    /// saving ([`Self::snapshot_before_apply`]); `None` reads it here. When
    /// it cannot be read, nothing is stopped (#2555 review).
    ///
    /// `reached_stop` is set once the service's container is stopped, on
    /// this host or on its worker: a failure before that applied nothing,
    /// which the update puts back ([`Self::put_previous_record_back`]).
    pub(super) async fn initialize_service_reverting(
        &self,
        service_id: i32,
        _held: &TlsLockHeld<'_>,
        previous: Option<&HashMap<String, serde_json::Value>>,
        snapshot: Option<super::apply_rollback::OriginalSnapshot>,
        reached_stop: &mut bool,
    ) -> Result<(), ExternalServiceError> {
        info!("Initializing service: {}", service_id);
        self.ensure_no_active_upgrade(service_id).await?;
        let service = self.get_service(service_id).await?;
        self.ensure_unambiguous_service_name(&service).await?;
        let parameters = self.get_service_parameters(service_id).await?;
        let service_type_enum = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;

        // Remote node — delegate to agent
        if let Some(node_id) = service.node_id {
            return self
                .initialize_service_remote(
                    service_id,
                    node_id,
                    &service,
                    &parameters,
                    &service_type_enum,
                    previous,
                    snapshot,
                    reached_stop,
                )
                .await;
        }

        // Local node — guard the profile contract before starting any container.
        if !self.local_workloads_enabled {
            return Err(ExternalServiceError::LocalWorkloadsDisabled {
                name: service.name.clone(),
            });
        }

        // ADR 093: the engine installs the server certificate when it
        // (re)creates the container. Transient: never stored with the
        // parameters. Empty for services without managed TLS.
        let mut parameters = parameters;
        for (key, value) in self.server_tls_parameters(&service, &parameters).await? {
            parameters.insert(key, value);
        }

        // Local node — use existing Docker-based service logic
        let service_instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type_enum,
            &parameters,
        )?;

        let config = ServiceConfig {
            name: service.name.clone(),
            service_type: ServiceType::from_str(&service.service_type).map_err(|_| {
                ExternalServiceError::InvalidServiceType {
                    id: service_id,
                    service_type: service.service_type.clone(),
                }
            })?,
            version: service.version.clone(),
            parameters: serde_json::to_value(parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize parameters: {}", e),
                }
            })?,
        };

        // Read before the container is stopped below: an edited host port that
        // is not applied starts the original again (so a running service
        // keeps answering), which a stopped service must not end up as. The
        // engine is told through the scope `init` and `start` run in.
        let was_stopped = service.status == "stopped";

        // What runs now, read before it is stopped: a failure below puts the
        // service back as it was, which for a running service means this
        // container answering again. When it cannot be read, nothing is
        // stopped (#2555 review).
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => {
                self.original_before_apply(&config, service_instance.as_ref())
                    .await
            }
        };
        snapshot.ensure_known(service_id, &service.name)?;
        let original = snapshot.into_original();
        let container_name = original
            .as_ref()
            .map(|original| original.name.clone())
            .unwrap_or_else(|| service_instance.get_docker_container_name());

        // Stop existing container if running (important for upgrades)
        info!("Stopping existing container for service {}", service_id);
        *reached_stop = true;
        if let Err(e) = service_instance.stop().await {
            // Log but don't fail - container might not exist yet
            info!("Could not stop container (may not exist): {}", e);
        }

        if let Err(failure) = self
            .apply_after_stop(service_id, was_stopped, service_instance.as_ref(), config)
            .await
        {
            return Err(self
                .roll_back_failed_apply(
                    &service,
                    service_type_enum,
                    was_stopped,
                    original,
                    previous,
                    Some(service_instance.as_ref()),
                    &container_name,
                    failure,
                )
                .await);
        }

        // An update (`previous` is what it replaced) of a service that was
        // stopped leaves it stopped: the edit is applied to its container,
        // which `init` or `start` may have started, and it is stopped again;
        // nobody asked for it to run (#2555 review). A start that falls back
        // to initializing passes no `previous`: it is asked to run.
        if was_stopped && previous.is_some() {
            return self
                .keep_stopped_after_apply(
                    &service,
                    StopAfterApply::Local(service_instance.as_ref()),
                    &container_name,
                )
                .await;
        }

        // `running`, or `starting` until the engine's readiness gate
        // confirms the service can serve a real request. Built from the
        // stored parameters, which now include the ports and credentials
        // `init()` inferred.
        let gate = self.readiness_gate_for(&service).await?;
        let mut service_update: external_services::ActiveModel = service.clone().into();
        let readiness = Self::apply_started_status(&service, &mut service_update, gate.as_deref());
        service_update.updated_at = Set(Utc::now());
        service_update.update(self.db.as_ref()).await?;
        if let (Some(gate), Some(attempt)) = (gate, readiness) {
            self.spawn_readiness_watch(service_id, gate, attempt, true);
        }

        // Attach to the overlay and publish `<service>.temps.local` so apps
        // scheduled on other nodes have an address that can actually work.
        // Best-effort: a healthy service must not be failed because the
        // overlay isn't bootstrapped (single-node installs never need it).
        if let Err(e) = self.register_standalone_service_dns(service_id).await {
            warn!(
                service_id,
                error = %e,
                "Failed to publish internal DNS record for service; cross-node linking \
                 will be refused at deploy time until this succeeds"
            );
        }

        Ok(())
    }

    /// Initialize a service on a remote node via the agent API.
    ///
    /// Anything that fails after its container was stopped is rolled back
    /// as on this host ([`Self::roll_back_failed_apply`]): the edited host
    /// ports (`previous`) are stored again, and a service that was running
    /// has its original container started again through the agent and
    /// confirmed by the agent's endpoint check, or its real state recorded
    /// (#2555 review).
    #[allow(
        clippy::too_many_arguments,
        reason = "the service, its node and what to put back after a failure are each distinct"
    )]
    async fn initialize_service_remote(
        &self,
        service_id: i32,
        node_id: i32,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        service_type: &ServiceType,
        previous: Option<&HashMap<String, serde_json::Value>>,
        snapshot: Option<super::apply_rollback::OriginalSnapshot>,
        reached_stop: &mut bool,
    ) -> Result<(), ExternalServiceError> {
        info!(
            "Initializing service {} on remote node {}",
            service_id, node_id
        );
        let client = self.get_remote_client(node_id).await?;

        let mut string_params = Self::string_parameters(parameters);

        let generated = remote_generated_secrets(service_type, &string_params);
        for (key, value) in &generated {
            string_params.insert((*key).to_string(), value.clone());
        }
        let mut create_params = self.build_remote_create_params(
            service_id,
            &service.name,
            service_type,
            &string_params,
        )?;
        // Keep the address the service's records name, and never take one
        // another record on the node still names.
        // Read before anything is stopped or created: a create refused here
        // leaves the current container as it is.
        create_params.overlay = Some(
            self.overlay_hint_for(service_id, node_id, parameters)
                .await?,
        );

        // What runs now, read before it is stopped: a failure below puts
        // the service back as it was (#2555 review).
        let container_name = create_params.name.clone();
        let was_stopped = service.status == "stopped";
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => {
                self.original_on_worker(&client, node_id, &container_name)
                    .await
            }
        };
        snapshot.ensure_known(service_id, &service.name)?;
        let original = snapshot.into_original();

        // Try to stop existing container first (ignore errors — may not exist)
        *reached_stop = true;
        if let Err(e) = client.stop_service(&container_name).await {
            info!(
                "Could not stop remote container {} (may not exist): {}",
                container_name, e
            );
        }

        if let Err(failure) = self
            .create_on_worker_after_stop(
                service_id,
                node_id,
                service,
                &client,
                create_params,
                generated,
            )
            .await
        {
            return Err(self
                .roll_back_failed_apply(
                    service,
                    *service_type,
                    was_stopped,
                    original,
                    previous,
                    None,
                    &container_name,
                    failure,
                )
                .await);
        }

        // An update of a service that was stopped leaves it stopped, as on
        // this host; a start's fallback (no `previous`) is asked to run.
        if was_stopped && previous.is_some() {
            return self
                .keep_stopped_after_apply(service, StopAfterApply::Worker(&client), &container_name)
                .await;
        }

        // Publish `<service>.temps.local` -> the overlay IP the agent
        // reported. Best-effort for the same reason as the local path.
        if let Err(e) = self.register_standalone_service_dns(service_id).await {
            warn!(
                service_id,
                node_id,
                error = %e,
                "Failed to publish internal DNS record for remote service; cross-node \
                 linking will be refused at deploy time until this succeeds"
            );
        }

        Ok(())
    }

    /// After an edit was applied to `service`, which was stopped: stop its
    /// container `container` again and record it `stopped`. A container
    /// that cannot be shown stopped (its stop failed, or its state cannot be
    /// read) may be serving, so the service is recorded `failed` and the
    /// update answers an error saying so, never success (#2555 review).
    async fn keep_stopped_after_apply(
        &self,
        service: &external_services::Model,
        stop: StopAfterApply<'_>,
        container: &str,
    ) -> Result<(), ExternalServiceError> {
        let service_id = service.id;
        let (stopped, still_running) = match stop {
            StopAfterApply::Local(instance) => {
                let stopped = instance.stop().await.map_err(|e| e.to_string());
                (stopped, self.container_may_be_running(container).await)
            }
            StopAfterApply::Worker(client) => {
                let stopped = client
                    .stop_service(container)
                    .await
                    .map_err(|e| e.to_string());
                let running = client
                    .service_status(container)
                    .await
                    .map_or(true, |status| status.running);
                (stopped, running)
            }
        };
        if !still_running {
            let mut update: external_services::ActiveModel = service.clone().into();
            update.status = Set("stopped".to_string());
            update.error_message = Set(None);
            update.updated_at = Set(Utc::now());
            update.update(self.db.as_ref()).await?;
            return Ok(());
        }
        let reason = match stopped {
            Err(stop_error) => format!("stopping it failed: {stop_error}"),
            Ok(()) => "it could not be shown stopped afterwards".to_string(),
        };
        let message = self
            .record_state(
                service_id,
                "failed",
                &format!(
                    "the update was applied to it while it was stopped, and its container \
                     '{container}' may be running ({reason}); it is recorded failed until it \
                     is stopped or started"
                ),
            )
            .await;
        Err(ExternalServiceError::Engine {
            service_id: Some(service_id),
            source: Box::new(EngineError::failed(&service.name, message)),
        })
    }

    /// The service's parameters as the text a worker's create request
    /// carries.
    pub(super) fn string_parameters(
        parameters: &HashMap<String, serde_json::Value>,
    ) -> HashMap<String, String> {
        parameters
            .iter()
            .map(|(k, v)| {
                let s = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (k.clone(), s)
            })
            .collect()
    }

    /// The container `service` runs in now, read before an update saves
    /// `parameters` for it: what [`Self::initialize_service_reverting`]
    /// would read before stopping it, on this host or through the agent of
    /// its worker. Read before saving, so an update whose original cannot
    /// be read changes nothing (#2555 review).
    pub(super) async fn snapshot_before_apply(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<super::apply_rollback::OriginalSnapshot, ExternalServiceError> {
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        if let Some(node_id) = service.node_id {
            let container = self
                .build_remote_create_params(
                    service.id,
                    &service.name,
                    &service_type,
                    &Self::string_parameters(parameters),
                )?
                .name;
            return Ok(match self.get_remote_client(node_id).await {
                Ok(client) => self.original_on_worker(&client, node_id, &container).await,
                Err(client_error) => super::apply_rollback::OriginalSnapshot::Unavailable {
                    container,
                    reason: format!(
                        "the agent of node {node_id} cannot be reached: {client_error}"
                    ),
                },
            });
        }
        let instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            parameters,
        )?;
        let config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: serde_json::to_value(parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize parameters: {}", e),
                }
            })?,
        };
        Ok(self.original_before_apply(&config, instance.as_ref()).await)
    }

    /// Create the service's container on worker `node_id` once the old one
    /// was stopped, and store what the agent reports it runs with. A create
    /// that failed is [`super::apply_rollback::ApplyFailure::Manager`]; once
    /// the agent created it, a failure to store what it runs with is
    /// [`super::apply_rollback::ApplyFailure::Committed`] with the port it
    /// reported.
    async fn create_on_worker_after_stop(
        &self,
        service_id: i32,
        node_id: i32,
        service: &external_services::Model,
        client: &crate::remote_service_client::RemoteServiceClient,
        create_params: crate::remote_service_client::RemoteServiceCreateParams,
        generated: Vec<(&'static str, String)>,
    ) -> Result<(), super::apply_rollback::ApplyFailure> {
        use super::apply_rollback::ApplyFailure;
        // Create the container on the remote node. A database in `enforce`
        // mode (ADR-055 Phase 4) is created from its admitted workload spec
        // through the agent's Docker driver; every other service sends the
        // agent's own request exactly as before.
        let response = if service.workload_mode.creates_from_spec() {
            self.create_remote_from_workload_spec(service, client, &create_params)
                .await
                .map_err(|e| {
                    ApplyFailure::Manager(ExternalServiceError::InitializationFailed {
                        id: service_id,
                        reason: format!("Remote agent create from workload spec failed: {}", e),
                    })
                })?
        } else {
            client.create_service(create_params).await.map_err(|e| {
                ApplyFailure::Manager(ExternalServiceError::InitializationFailed {
                    id: service_id,
                    reason: format!("Remote agent create_service failed: {}", e),
                })
            })?
        };
        let live_ports = Some(std::collections::BTreeMap::from([(
            "port".to_string(),
            response.host_port.to_string(),
        )]));
        let committed = |error: ExternalServiceError| ApplyFailure::Committed {
            error: Box::new(error),
            live_ports: live_ports.clone(),
        };

        info!(
            "Service {} created on node {} — container {} (port {})",
            service_id, node_id, response.container_name, response.host_port
        );

        // Store the host_port as an inferred parameter so env-var generation works
        let mut inferred = HashMap::new();
        inferred.insert("port".to_string(), response.host_port.to_string());
        inferred.insert("container_id".to_string(), response.container_id.clone());
        // The agent reports the container's `temps-overlay` IP when it
        // attached one. That IP is the ONLY address another node can use to
        // reach this service — the published host port binds to 127.0.0.1
        // on the worker — so persist it and publish it as DNS below.
        // With it, when the agent read it (its stamp, or when its answer was
        // received from an agent that does not stamp): a heartbeat report it
        // made before this (re)create, still waiting to be followed, is
        // older and does not move it back. No usable address, no order: the
        // stored address and its order are kept as they are.
        let mut observed = None;
        if let Some(compute_ip) = response
            .compute_ip
            .as_deref()
            .map(str::trim)
            .filter(|ip| !ip.is_empty())
        {
            inferred.insert("compute_ip".to_string(), compute_ip.to_string());
            observed = Some(temps_service_protocol::ObservationOrder::of(
                response.observed.clone(),
                Utc::now(),
            ));
        }
        inferred.insert(
            "container_name".to_string(),
            response.container_name.clone(),
        );
        // The container now runs with these: store them as the local
        // engine's `init` would.
        for (key, value) in generated {
            inferred.insert(key.to_string(), value);
        }

        // Persist inferred parameters
        let mut current_params = self
            .get_service_parameters(service_id)
            .await
            .map_err(committed)?;
        Self::merge_created_parameters(&mut current_params, inferred, observed.as_ref());
        let config_json = serde_json::to_string(&current_params).map_err(|e| {
            committed(ExternalServiceError::InternalError {
                reason: format!("Failed to serialize updated params: {}", e),
            })
        })?;
        let encrypted_config = self
            .encryption_service
            .encrypt_string(&config_json)
            .map_err(|e| {
                committed(ExternalServiceError::InternalError {
                    reason: format!("Failed to encrypt updated params: {}", e),
                })
            })?;

        let mut service_update: external_services::ActiveModel = service.clone().into();
        service_update.status = Set("running".to_string());
        service_update.config = Set(Some(encrypted_config));
        service_update.updated_at = Set(Utc::now());
        self.persist_service_config(service_id, service_update)
            .await
            .map(|_| ())
            .map_err(committed)
    }

    /// Merge what a remote (re)create inferred into the service's stored
    /// parameters `current`: the inferred keys replace what is stored, the
    /// others are only added. `observed` is where the agent's answer stands,
    /// recorded with the address it answered: an answer without one leaves
    /// the stored address and its order as they are, so a heartbeat report
    /// made before the stored address cannot replace it afterwards.
    /// (Persisting keeps the newer address and order under the row lock, in
    /// case one was stored after `current` was read.)
    fn merge_created_parameters(
        current: &mut HashMap<String, serde_json::Value>,
        inferred: HashMap<String, String>,
        observed: Option<&temps_service_protocol::ObservationOrder>,
    ) {
        if inferred.contains_key("compute_ip") {
            super::service_addresses::record_observation(current, observed);
        }
        for (key, value) in inferred {
            if Self::is_inferred_parameter(&key) || !current.contains_key(&key) {
                current.insert(key, serde_json::Value::String(value));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Cluster initialization
    // -----------------------------------------------------------------------

    /// Initialize a plugin-owned service instance from its stored config and
    /// persist whatever the engine inferred back onto the row.
    ///
    /// The blob and kv plugins construct their own `RustfsService` /
    /// `RedisService` and used to call `init()` directly, dropping the
    /// inferred parameters. That let `external_services.config` drift from
    /// the container it describes — most consequentially the port, which
    /// `ExternalService::health_probe` reads straight out of the stored
    /// config rather than from the live instance.
    ///
    /// On an install upgraded across the #495 naming fix, the stored port is
    /// the one the pre-fix manager container took. Uploads are fine (they go
    /// through the instance, which adopts the running container's real
    /// port), but the health monitor probes the stale port — so the console
    /// reports Blob as down the moment the leftover container is removed,
    /// while the service is actually healthy. Writing back on this path
    /// keeps the row describing the container that exists.
    ///
    /// Only genuinely inferred keys are merged (see
    /// `is_inferred_parameter`), so operator-set configuration such as
    /// `docker_image` or `access_key` is never overwritten.
    pub async fn initialize_plugin_service(
        &self,
        service_id: i32,
        service_instance: &dyn ExternalService,
    ) -> Result<(), ExternalServiceError> {
        let config = self.get_service_config(service_id).await?;
        // Enabling or booting a plugin's own service is a lifecycle
        // operation: its `init` may replace a drifted container
        // ([`crate::externalsvc::may_replace_existing_container`]), and keeps
        // a service that was stopped stopped.
        let was_stopped = self.get_service(service_id).await?.status == "stopped";

        let inferred_params = crate::externalsvc::with_service_was_stopped(
            was_stopped,
            service_instance.init(config),
        )
        .await
        .map_err(|e| {
            ExternalServiceError::from_engine(service_id, e, |reason| {
                ExternalServiceError::InitializationFailed {
                    id: service_id,
                    reason,
                }
            })
        })?;

        // Persisting is best-effort. By this point the instance is
        // initialized and the service is usable, so failing the caller would
        // turn a working enable into a 500 over bookkeeping. A stale row
        // only degrades health reporting, and the next successful start or
        // enable rewrites it.
        if let Err(e) = self
            .store_inferred_parameters(service_id, service_instance, inferred_params)
            .await
        {
            warn!(
                service_id,
                error = %e,
                "Service initialized, but its inferred parameters could not be persisted — \
                 health checks may report a stale port until the next start"
            );
        }

        Ok(())
    }

    /// Start a stopped service: through its node's agent when it runs on a
    /// worker, otherwise through its local engine, falling back to
    /// re-initializing it when the start fails. A local standalone service
    /// reports `starting` until its readiness gate confirms it.
    pub async fn start_service(
        &self,
        service_id: i32,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let always = || async { Ok::<(), std::convert::Infallible>(()) };
        match self.start_service_if(service_id, always).await {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// [`Self::start_service`] for a caller whose permission must still hold
    /// once the service's lock is taken, as for [`Self::update_service_if`]:
    /// the start waits for any update, upgrade, recreate or stop of the
    /// service, and `still_allowed` runs after it got the lock and before
    /// anything is read or started, so a caller whose access was revoked
    /// while waiting starts nothing. Its error is returned as is, outside
    /// the start's own result.
    pub async fn start_service_if<E, Fut>(
        &self,
        service_id: i32,
        still_allowed: impl FnOnce() -> Fut,
    ) -> Result<Result<ExternalServiceInfo, ExternalServiceError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        // ADR 093: a standalone start reads the TLS mode and certificate it
        // starts the container with; a mode change waits for it, and it
        // waits for a mode change, so neither undoes the other.
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        still_allowed().await?;
        Ok(self.start_service_locked(service_id, held).await)
    }

    async fn start_service_locked(
        &self,
        service_id: i32,
        held: TlsLockHeld<'_>,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        self.ensure_no_active_upgrade(service_id).await?;
        let service = self.get_service(service_id).await?;
        self.ensure_unambiguous_service_name(&service).await?;
        // Never fall back to `initialize_service` here: that builds a
        // standalone container under the service's own name.
        if service.topology == "cluster" {
            // A cluster's data nodes take the lock in their own TLS pass.
            drop(held);
            self.run_cluster_lifecycle(service_id, ClusterLifecycleAction::Start)
                .await?;
            return self.get_service_info(service_id).await;
        }
        let service_type_enum = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service_id).await?;

        // Remote node — delegate to agent
        if let Some(node_id) = service.node_id {
            let client = self.get_remote_client(node_id).await?;
            let container_name = self
                .resolve_remote_container_name(
                    &client,
                    service.id,
                    &service.name,
                    service_type_enum,
                    &parameters,
                )
                .await?;

            match client.start_service(&container_name).await {
                Ok(()) => {}
                Err(e) => {
                    info!(
                        "Remote start failed for service {} ({}), falling back to initialize: {}",
                        service_id, service.name, e
                    );
                    self.initialize_service_holding(service_id, &held)
                        .await
                        .map_err(|init_err| {
                            Self::start_fallback_failure(service_id, &e, init_err)
                        })?;
                    return self.get_service_info(service_id).await;
                }
            }
        } else {
            // Local node — guard the profile contract before starting any container.
            if !self.local_workloads_enabled {
                return Err(ExternalServiceError::LocalWorkloadsDisabled {
                    name: service.name.clone(),
                });
            }

            let service_instance = self.create_service_instance_for_parameters(
                service.name.clone(),
                service_type_enum,
                &parameters,
            )?;

            // A freshly-constructed instance has no in-memory config, so
            // `start()` can't resolve an imported service's real container
            // name (it only lives in `config.container_name`). Hydrate it via
            // `init()` first — same fix as `stop_service` — so `start()`
            // targets the real container instead of failing with
            // "configuration not found" and falling back to a full
            // re-initialize.
            #[allow(deprecated)]
            let needs_config_hydration = matches!(
                service_type_enum,
                ServiceType::Mariadb
                    | ServiceType::Postgres
                    | ServiceType::Redis
                    | ServiceType::Mongodb
                    | ServiceType::Minio
            );
            if needs_config_hydration {
                let parameters = self.get_service_parameters(service_id).await?;
                if parameters.contains_key("container_name") {
                    let service_config = ServiceConfig {
                        name: service.name.clone(),
                        service_type: service_type_enum,
                        version: service.version.clone(),
                        parameters: serde_json::to_value(parameters).map_err(|e| {
                            ExternalServiceError::InternalError {
                                reason: format!("Failed to serialize parameters: {}", e),
                            }
                        })?,
                    };
                    service_instance.init(service_config).await.map_err(|e| {
                        ExternalServiceError::from_engine(service_id, e, |e| {
                            ExternalServiceError::StartFailed {
                                id: service_id,
                                reason: format!(
                                    "Failed to initialize imported {} service before start: {}",
                                    service_type_enum, e
                                ),
                            }
                        })
                    })?;
                }
            }

            // A managed PostgreSQL service is started with its stored
            // configuration loaded (`force_recreate` = load it, then
            // `start()`), so start-time drift repair (archive_mode,
            // shared_preload_libraries) has a specification to rebuild from.
            // Without it, start() can only start the existing container as
            // it is. The repair itself goes through the recreate guard.
            let managed_postgres = matches!(service_type_enum, ServiceType::Postgres)
                && !parameters.contains_key("container_name");
            // A managed container that no longer exists is created afresh
            // by re-initialisation, which stores the host port it actually
            // bound (a port retry happens when the old one is now taken).
            // Starting it through the provider would keep that port only in
            // memory and leave the service's connection details stale.
            if managed_postgres {
                let docker = self.require_docker()?;
                let container = service_instance.get_docker_container_name();
                match docker
                    .inspect_container(
                        &container,
                        None::<bollard::query_parameters::InspectContainerOptions>,
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => {
                        info!(
                            "Container {} of service {} ({}) is missing; re-initializing it",
                            container, service_id, service.name
                        );
                        self.initialize_service_holding(service_id, &held).await?;
                        return self.get_service_info(service_id).await;
                    }
                    Err(e) => {
                        return Err(ExternalServiceError::DockerError {
                            id: service_id,
                            reason: format!(
                                "Failed to inspect container '{}' before starting service {}: {}",
                                container, service_id, e
                            ),
                        })
                    }
                }
            }
            // A shared-memory size saved while the service was not running
            // is applied now: its container keeps the size it was created
            // with until it is recreated, and a start is the moment the
            // operator asked for it to run again.
            if self
                .apply_saved_shm_before_start(
                    &service,
                    &parameters,
                    &service_instance.get_docker_container_name(),
                    &held,
                )
                .await?
            {
                return self.get_service_info(service_id).await;
            }
            let start_result = if managed_postgres {
                // ADR 093: start-time drift repair must know the TLS state
                // (and have the certificate) or it cannot apply it.
                let mut parameters = parameters.clone();
                for (key, value) in self.server_tls_parameters(&service, &parameters).await? {
                    parameters.insert(key, value);
                }
                let service_config = ServiceConfig {
                    name: service.name.clone(),
                    service_type: service_type_enum,
                    version: service.version.clone(),
                    parameters: serde_json::to_value(&parameters).map_err(|e| {
                        ExternalServiceError::InternalError {
                            reason: format!(
                                "Failed to serialize parameters of service {}: {}",
                                service_id, e
                            ),
                        }
                    })?,
                };
                service_instance.force_recreate(service_config).await
            } else {
                // With the stored configuration loaded, so changed
                // environment overrides are reconciled on start.
                let service_config = ServiceConfig {
                    name: service.name.clone(),
                    service_type: service_type_enum,
                    version: service.version.clone(),
                    parameters: serde_json::to_value(&parameters).map_err(|e| {
                        ExternalServiceError::InternalError {
                            reason: format!(
                                "Failed to serialize parameters of service {}: {}",
                                service_id, e
                            ),
                        }
                    })?,
                };
                service_instance.start_with_config(service_config).await
            };
            match start_result {
                Ok(()) => {}
                Err(e) => {
                    // The guard's verdict is final. Re-initialising would
                    // stop whatever holds the container's name and recreate
                    // it again -- over an original that is still set aside,
                    // or a replacement that failed verification.
                    if let Some(guard_failure) =
                        Self::guard_failure_for_start(service_id, &service.name, &e)
                    {
                        return Err(guard_failure);
                    }
                    info!(
                        "Direct start failed for service {} ({}), falling back to initialize: {}",
                        service_id, service.name, e
                    );
                    self.initialize_service_holding(service_id, &held)
                        .await
                        .map_err(|init_err| {
                            Self::start_fallback_failure(service_id, &e, init_err)
                        })?;
                    return self.get_service_info(service_id).await;
                }
            }
        }

        // `running`, or `starting` until the engine's readiness gate
        // confirms the restarted service can serve a real request.
        let gate = self.readiness_gate_for(&service).await?;
        let mut service_update: external_services::ActiveModel = service.clone().into();
        let readiness = Self::apply_started_status(&service, &mut service_update, gate.as_deref());
        service_update.updated_at = Set(Utc::now());
        service_update.update(self.db.as_ref()).await?;
        if let (Some(gate), Some(attempt)) = (gate, readiness) {
            self.spawn_readiness_watch(service_id, gate, attempt, true);
        }

        // Refresh the WAL health snapshot immediately for Postgres services.
        // The reconcile-on-start path may have recreated the container with a
        // different archive_mode; without this refresh, the UI would keep
        // showing the pre-recreate snapshot for up to one health-monitor
        // cycle (~30s). Failure is non-fatal — the background monitor will
        // converge on its own.
        if service_type_enum == ServiceType::Postgres {
            if let Err(e) = self.refresh_postgres_wal_health(service_id).await {
                tracing::debug!(
                    "Failed to refresh WAL health snapshot for service {} after start: {} (non-fatal)",
                    service_id,
                    e
                );
            }
        }

        // Docker hands out a fresh IP whenever a container is recreated, and
        // `start()` reconciles (and may recreate) the container. Re-publish
        // the A record so `<service>.temps.local` never points at a dead
        // address. Best-effort — a running service must not be reported as
        // failed because DNS is unavailable.
        if let Err(e) = self.register_standalone_service_dns(service_id).await {
            warn!(
                service_id,
                error = %e,
                "Failed to refresh internal DNS record after starting service"
            );
        }

        self.get_service_info(service_id).await
    }

    /// The error for a start whose fallback to re-initialising failed too. An
    /// engine error the caller can act on keeps its own status, such as the 404
    /// for an imported container that no longer exists; anything else reports
    /// both failures.
    fn start_fallback_failure(
        service_id: i32,
        start_error: &impl std::fmt::Display,
        init_err: ExternalServiceError,
    ) -> ExternalServiceError {
        match init_err {
            ExternalServiceError::Engine { .. } => init_err,
            other => ExternalServiceError::StartFailed {
                id: service_id,
                reason: format!(
                    "Start failed: {}. Re-initialize also failed: {}",
                    start_error, other
                ),
            },
        }
    }

    /// An engine failure while (re)initializing a service. The recreate
    /// guard's verdict stays typed, so a caller can tell it apart and never
    /// re-initialize over it ([`Self::guard_failure_for_start`]): a refusal
    /// is [`ExternalServiceError::DataSafetyRefusal`], a failed replacement
    /// an [`ExternalServiceError::Engine`] holding the guard's error.
    pub(super) fn initialization_failure(
        service_id: i32,
        name: &str,
        error: EngineError,
        prefix: &str,
    ) -> ExternalServiceError {
        match error {
            EngineError::RecreateGuard(guard) if guard.is_refusal() => {
                ExternalServiceError::DataSafetyRefusal {
                    service_id,
                    name: name.to_string(),
                    reason: guard.to_string(),
                }
            }
            guard @ EngineError::RecreateGuard(_) => ExternalServiceError::Engine {
                service_id: Some(service_id),
                source: Box::new(guard),
            },
            other => ExternalServiceError::from_engine(service_id, other, |reason| {
                ExternalServiceError::InitializationFailed {
                    id: service_id,
                    reason: format!("{prefix}{reason}"),
                }
            }),
        }
    }

    /// Whether a service whose `init` failed with `error` must be made sure
    /// to be stopped: it was stopped before the update (`was_stopped`), and
    /// the edited host port was not applied. The engine starts the original
    /// container again only for a running service; a stopped one would be
    /// serving while it is reported stopped.
    fn stays_stopped_after_failed_init(was_stopped: bool, error: &EngineError) -> bool {
        was_stopped && matches!(error, EngineError::HostPortNotApplied { .. })
    }

    /// Make sure the original container of a service that was stopped before
    /// the update is stopped, when its `init` or `start` failed with an
    /// unapplied host port ([`Self::stays_stopped_after_failed_init`]). The
    /// engine leaves it stopped
    /// ([`crate::externalsvc::finish_drift_recreate`]); this stop is the
    /// backstop for anything that started it all the same.
    ///
    /// Returns the error to report: `error` itself, or, when that stop
    /// failed, `error` naming the failure. The service is then marked
    /// `failed` rather than left `stopped`: its container may be serving, and
    /// the health monitor skips a stopped service.
    pub(super) async fn keep_stopped_after_unapplied_port(
        &self,
        service_id: i32,
        was_stopped: bool,
        mut error: EngineError,
        service_instance: &dyn ExternalService,
    ) -> EngineError {
        if !Self::stays_stopped_after_failed_init(was_stopped, &error) {
            return error;
        }
        warn!(
            service_id,
            "The edited host port of stopped service {} was not applied; making sure its original container is stopped",
            service_id
        );
        let Err(stop_error) = service_instance.stop().await else {
            return error;
        };
        error!(
            service_id,
            error = %stop_error,
            "Could not stop the original container of stopped service {} after its edited host port was not applied; marking it failed",
            service_id
        );
        if let EngineError::HostPortNotApplied { reason, .. } = &mut error {
            reason.push_str(&format!(
                "; making sure its container is stopped failed, so it may be running: \
                 {stop_error}. \
                 The service is marked failed until it is stopped or started"
            ));
        }
        self.mark_failed_after_unstoppable_container(service_id, &error)
            .await;
        error
    }

    /// Mark service `service_id` `failed` with `error` as its message, when
    /// its original container could not be stopped after an edited host port
    /// was not applied ([`Self::keep_stopped_after_unapplied_port`]). Only
    /// while it is still `stopped`: a status written since by another action
    /// is newer and stays. A failed write is logged; the error returned to
    /// the caller already says the container may be running.
    async fn mark_failed_after_unstoppable_container(&self, service_id: i32, error: &EngineError) {
        let marked = external_services::Entity::update_many()
            .col_expr(
                external_services::Column::Status,
                sea_orm::sea_query::Expr::value("failed"),
            )
            .col_expr(
                external_services::Column::ErrorMessage,
                sea_orm::sea_query::Expr::value(Some(error.to_string())),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .filter(external_services::Column::Status.eq("stopped"))
            .exec(self.db.as_ref())
            .await;
        if let Err(db_error) = marked {
            error!(
                service_id,
                error = %db_error,
                "Could not mark service {} failed after its original container could not be stopped",
                service_id
            );
        }
    }

    /// Whether `error` is the recreate guard's verdict on a replacement:
    /// re-initializing after it would stop whatever holds the container's
    /// name and recreate it again, over an original that may still be set
    /// aside or a replacement that failed verification.
    pub(super) fn is_recreate_guard_verdict(error: &ExternalServiceError) -> bool {
        match error {
            ExternalServiceError::DataSafetyRefusal { .. } => true,
            ExternalServiceError::Engine { source, .. } => matches!(
                source.as_ref(),
                EngineError::RecreateGuard(_) | EngineError::HostPortNotApplied { .. }
            ),
            _ => false,
        }
    }

    /// The error to return from a failed start when the failure came from
    /// the recreate guard, or `None` for any other failure (which may fall
    /// back to re-initialising the service). A guard error is never retried
    /// through `initialize_service`: it stops the container that holds the
    /// name and recreates it again, which is exactly what the guard just
    /// refused or failed to complete safely.
    ///
    /// Environment overrides and an edited host port that could not be
    /// applied are final too: the original container was started unchanged,
    /// and re-initialising would only attempt the same replacement again.
    fn guard_failure_for_start(
        service_id: i32,
        name: &str,
        error: &EngineError,
    ) -> Option<ExternalServiceError> {
        if let EngineError::HostPortNotApplied {
            service,
            container,
            ports,
            reason,
        } = error
        {
            return Some(ExternalServiceError::Engine {
                service_id: Some(service_id),
                source: Box::new(EngineError::HostPortNotApplied {
                    service: service.clone(),
                    container: container.clone(),
                    ports: ports.clone(),
                    reason: reason.clone(),
                }),
            });
        }
        if let EngineError::EnvOverridesNotApplied {
            service,
            container,
            reason,
        } = error
        {
            return Some(ExternalServiceError::Engine {
                service_id: Some(service_id),
                source: Box::new(EngineError::EnvOverridesNotApplied {
                    service: service.clone(),
                    container: container.clone(),
                    reason: reason.clone(),
                }),
            });
        }
        let EngineError::RecreateGuard(guard) = error else {
            return None;
        };
        Some(if guard.is_refusal() {
            ExternalServiceError::DataSafetyRefusal {
                service_id,
                name: name.to_string(),
                reason: guard.to_string(),
            }
        } else {
            ExternalServiceError::StartFailed {
                id: service_id,
                reason: guard.to_string(),
            }
        })
    }

    /// Stop a running service: through its node's agent when it runs on a
    /// worker, otherwise through its local engine.
    pub async fn stop_service(
        &self,
        service_id: i32,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let always = || async { Ok::<(), std::convert::Infallible>(()) };
        match self.stop_service_if(service_id, always).await {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// [`Self::stop_service`] for a caller whose permission must still hold
    /// once nothing else is changing the service: a standalone stop waits
    /// for any start, update or recreate of the service, and `still_allowed`
    /// runs after it got the service's lock and before the container is
    /// stopped, so a caller whose access was revoked while waiting stops
    /// nothing. A cluster's stop does not wait for that lock (its members
    /// take their own), so it is checked right before it runs. Its error is
    /// returned as is, outside the stop's own result.
    pub async fn stop_service_if<E, Fut>(
        &self,
        service_id: i32,
        still_allowed: impl FnOnce() -> Fut,
    ) -> Result<Result<ExternalServiceInfo, ExternalServiceError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        let service = match self.get_service(service_id).await {
            Ok(service) => service,
            Err(error) => return Ok(Err(error)),
        };
        if let Err(error) = self.ensure_unambiguous_service_name(&service).await {
            return Ok(Err(error));
        }
        // A cluster has no container under the service's own name: its
        // monitor and data nodes are separate, suffixed members.
        if service.topology == "cluster" {
            still_allowed().await?;
            return Ok(self.stop_cluster(service_id).await);
        }
        // Held until the row says stopped: a start or a recreate (Apply now,
        // a new shm size) holds the same lock, so one waits for the other and
        // a recreate that re-reads the status afterwards sees this stop.
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        still_allowed().await?;
        Ok(self.stop_standalone_locked(service, held).await)
    }

    async fn stop_cluster(
        &self,
        service_id: i32,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        self.run_cluster_lifecycle(service_id, ClusterLifecycleAction::Stop)
            .await?;
        self.get_service_info(service_id).await
    }

    async fn stop_standalone_locked(
        &self,
        service: external_services::Model,
        _held: TlsLockHeld<'_>,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let service_id = service.id;
        let service_type_enum = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service_id).await?;

        // Remote node — delegate to agent
        if let Some(node_id) = service.node_id {
            let client = self.get_remote_client(node_id).await?;
            let container_name = self
                .resolve_remote_container_name(
                    &client,
                    service.id,
                    &service.name,
                    service_type_enum,
                    &parameters,
                )
                .await?;

            client.stop_service(&container_name).await.map_err(|e| {
                ExternalServiceError::StopFailed {
                    id: service_id,
                    reason: e.to_string(),
                }
            })?;
        } else {
            // Local node
            let service_instance = self.create_service_instance_for_parameters(
                service.name.clone(),
                service_type_enum,
                &parameters,
            )?;

            #[allow(deprecated)]
            let needs_config_hydration = matches!(
                service_type_enum,
                ServiceType::Mariadb
                    | ServiceType::Postgres
                    | ServiceType::Redis
                    | ServiceType::Mongodb
                    | ServiceType::Minio
            );
            if needs_config_hydration {
                let parameters = self.get_service_parameters(service_id).await?;
                if parameters.contains_key("container_name") {
                    let service_config = ServiceConfig {
                        name: service.name.clone(),
                        service_type: service_type_enum,
                        version: service.version.clone(),
                        parameters: serde_json::to_value(parameters).map_err(|e| {
                            ExternalServiceError::InternalError {
                                reason: format!("Failed to serialize parameters: {}", e),
                            }
                        })?,
                    };
                    service_instance.init(service_config).await.map_err(|e| {
                        ExternalServiceError::from_engine(service_id, e, |e| {
                            ExternalServiceError::StopFailed {
                                id: service_id,
                                reason: format!(
                                    "Failed to initialize imported {} service before stop: {}",
                                    service_type_enum, e
                                ),
                            }
                        })
                    })?;
                }
            }

            service_instance.stop().await.map_err(|error| {
                ExternalServiceError::from_engine(service_id, error, |reason| {
                    ExternalServiceError::StopFailed {
                        id: service_id,
                        reason,
                    }
                })
            })?;
        }

        // Update status to stopped
        let mut service_update: external_services::ActiveModel = service.into();
        service_update.status = Set("stopped".to_string());
        service_update.updated_at = Set(Utc::now());
        service_update.update(self.db.as_ref()).await?;

        self.get_service_info(service_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An edited host port that is not applied leaves a stopped service
    /// stopped, while a running one keeps its restarted original; any other
    /// failure changes nothing.
    #[test]
    fn only_a_stopped_service_is_stopped_again_after_its_port_was_not_applied() {
        let not_applied = EngineError::HostPortNotApplied {
            service: "orders".to_string(),
            container: "postgres-orders".to_string(),
            ports: "host port for 5432/tcp is 5433, not 5599".to_string(),
            reason: crate::externalsvc::NOT_APPLIED_ROLLED_BACK.to_string(),
        };
        assert!(ExternalServiceManager::stays_stopped_after_failed_init(
            true,
            &not_applied
        ));
        assert!(!ExternalServiceManager::stays_stopped_after_failed_init(
            false,
            &not_applied
        ));
        assert!(!ExternalServiceManager::stays_stopped_after_failed_init(
            true,
            &EngineError::failed("orders", "image pull failed")
        ));
    }

    /// A service whose engine applies drift on `start` (MongoDB) and only
    /// counts how often it is stopped; with `stop_fails`, every stop fails.
    struct CountsStops {
        stops: std::sync::atomic::AtomicUsize,
        stop_fails: bool,
    }

    impl CountsStops {
        fn new(stop_fails: bool) -> Self {
            Self {
                stops: std::sync::atomic::AtomicUsize::new(0),
                stop_fails,
            }
        }

        fn stops(&self) -> usize {
            self.stops.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl ExternalService for CountsStops {
        async fn init(
            &self,
            _config: ServiceConfig,
        ) -> crate::externalsvc::error::Result<HashMap<String, String>> {
            Ok(HashMap::new())
        }
        async fn health_check(&self) -> crate::externalsvc::error::Result<bool> {
            Ok(true)
        }
        fn get_type(&self) -> ServiceType {
            ServiceType::Mongodb
        }
        fn get_name(&self) -> String {
            "orders".to_string()
        }
        fn get_connection_info(&self) -> crate::externalsvc::error::Result<String> {
            Ok(String::new())
        }
        async fn cleanup(&self) -> crate::externalsvc::error::Result<()> {
            Ok(())
        }
        fn get_parameter_schema(&self) -> Option<serde_json::Value> {
            None
        }
        async fn start(&self) -> crate::externalsvc::error::Result<()> {
            Ok(())
        }
        async fn stop(&self) -> crate::externalsvc::error::Result<()> {
            self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.stop_fails {
                return Err(EngineError::failed(
                    "orders",
                    "Failed to stop MongoDB container mongodb-orders: daemon unavailable",
                ));
            }
            Ok(())
        }
        async fn remove(&self) -> crate::externalsvc::error::Result<()> {
            Ok(())
        }
        fn get_environment_variables(
            &self,
            _parameters: &HashMap<String, String>,
        ) -> crate::externalsvc::error::Result<HashMap<String, String>> {
            Ok(HashMap::new())
        }
        fn get_docker_environment_variables(
            &self,
            _parameters: &HashMap<String, String>,
        ) -> crate::externalsvc::error::Result<HashMap<String, String>> {
            Ok(HashMap::new())
        }
        fn get_local_address(
            &self,
            _service_config: ServiceConfig,
        ) -> crate::externalsvc::error::Result<String> {
            Ok(String::new())
        }
        fn get_effective_address(
            &self,
            _service_config: ServiceConfig,
        ) -> crate::externalsvc::error::Result<(String, String)> {
            Ok((String::new(), String::new()))
        }
        fn get_docker_container_name(&self) -> String {
            "mongodb-orders".to_string()
        }
        fn get_docker_internal_port(&self) -> String {
            "27017".to_string()
        }
    }

    /// Review of #2555: an edit applied to a stopped service (an image-only
    /// edit of a stopped MariaDB or Garage service, which have no upgrade,
    /// or any other edit) left its container running and recorded it
    /// `starting`/`running`: nobody asked it to run. It is stopped again and
    /// stays `stopped`; one that cannot be shown stopped is recorded `failed`
    /// and the update answers an error, never success.
    #[tokio::test]
    async fn a_stopped_service_stays_stopped_after_an_applied_update() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/mongodb-orders/json",
            200,
            serde_json::json!({ "Id": "replacement", "State": { "Running": false } }),
        );
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/mongodb-busy/json",
            200,
            serde_json::json!({ "Id": "replacement", "State": { "Running": true } }),
        );
        let mut service = crate::services::test_support::encrypted_service_model(
            7,
            serde_json::json!({ "port": "27017" }),
        );
        service.status = "stopped".to_string();
        for (container, stop_fails) in [("mongodb-orders", false), ("mongodb-busy", true)] {
            let db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([vec![service.clone()]])
                    .append_exec_results([sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let manager = ExternalServiceManager::new(
                db.clone(),
                Arc::new(temps_core::EncryptionService::new_from_password("x")),
                Arc::new(fake.docker()),
                Arc::new(temps_dns::DnsRegistry::new(db.clone())),
            );
            let engine = CountsStops::new(stop_fails);

            let result = manager
                .keep_stopped_after_apply(&service, StopAfterApply::Local(&engine), container)
                .await;

            assert_eq!(engine.stops(), 1, "its container is stopped again");
            drop(manager);
            let log = format!(
                "{:?}",
                Arc::try_unwrap(db)
                    .unwrap_or_else(|_| panic!("the connection is still shared"))
                    .into_transaction_log()
            );
            assert!(
                !log.contains("\"running\"") && !log.contains("\"starting\""),
                "never recorded as running: {log}"
            );
            if stop_fails {
                let error = result.expect_err("a container that may be serving is no success");
                assert!(error.to_string().contains("recorded failed"), "{error}");
                assert!(log.contains("\"failed\""), "{log}");
            } else {
                result.expect("the edit is applied and the service stays stopped");
                assert!(log.contains("\"stopped\""), "{log}");
            }
        }
    }

    fn port_not_applied() -> EngineError {
        EngineError::HostPortNotApplied {
            service: "orders".to_string(),
            container: "mongodb-orders".to_string(),
            ports: "host port for 27017/tcp is 27018, not 27100".to_string(),
            reason: crate::externalsvc::NOT_APPLIED_ROLLED_BACK.to_string(),
        }
    }

    /// A manager on `db` whose Docker client value never connects: the
    /// backstop only talks to the service instance and the database.
    fn manager_on(db: Arc<sea_orm::DatabaseConnection>) -> ExternalServiceManager {
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:1",
            1,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("docker client value");
        ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "unapplied-port-backstop-test",
            )),
            Arc::new(docker),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        )
    }

    /// The same backstop runs whether `init` or `start` reported the
    /// unapplied port: MongoDB applies drift on `start`. A stopped service
    /// has its container stopped and keeps its status and error; a running
    /// service, or any other failure, is left alone. Nothing is written.
    #[tokio::test]
    async fn a_stopped_service_is_stopped_again_whichever_step_reports_the_port() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let manager = manager_on(db.clone());
        let service = CountsStops::new(false);

        let error = manager
            .keep_stopped_after_unapplied_port(7, true, port_not_applied(), &service)
            .await;
        assert_eq!(service.stops(), 1);
        assert_eq!(error.to_string(), port_not_applied().to_string());

        manager
            .keep_stopped_after_unapplied_port(7, false, port_not_applied(), &service)
            .await;
        manager
            .keep_stopped_after_unapplied_port(
                7,
                true,
                EngineError::failed("orders", "image pull failed"),
                &service,
            )
            .await;
        assert_eq!(service.stops(), 1);
        drop(manager);
        let db = Arc::try_unwrap(db).expect("only the test holds the connection");
        assert!(
            db.into_transaction_log().is_empty(),
            "a stopped container leaves the service as it was"
        );
    }

    /// When the second stop fails too, the container of a service reported
    /// `stopped` may be serving, and the health monitor skips a stopped
    /// service. The error names the failed stop, and the service is marked
    /// `failed`, only while it is still `stopped`.
    #[tokio::test]
    async fn a_failed_second_stop_is_reported_and_the_service_is_not_left_stopped() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let manager = manager_on(db.clone());
        let service = CountsStops::new(true);

        let error = manager
            .keep_stopped_after_unapplied_port(7, true, port_not_applied(), &service)
            .await;
        assert_eq!(service.stops(), 1);
        let message = error.to_string();
        assert!(
            message.contains("making sure its container is stopped failed")
                && message.contains("daemon unavailable"),
            "the failed stop is returned: {message}"
        );
        assert!(message.contains("marked failed"), "{message}");

        drop(manager);
        let db = Arc::try_unwrap(db).expect("only the test holds the connection");
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1, "one status write: {log:?}");
        let write = format!("{:?}", log[0]);
        assert!(
            write.contains("UPDATE \\\"external_services\\\""),
            "{write}"
        );
        assert!(write.contains("SET \\\"status\\\" = $1"), "{write}");
        assert!(
            write.contains("AND \\\"external_services\\\".\\\"status\\\" = $5"),
            "{write}"
        );
        assert!(write.contains("String(Some(\"failed\"))"), "{write}");
        assert!(
            write.contains("String(Some(\"stopped\"))"),
            "only while still stopped: {write}"
        );
    }

    #[cfg(feature = "docker-tests")]
    use crate::externalsvc::ServiceType;
    use crate::services::test_support::*;
    #[cfg(feature = "docker-tests")]
    use serde_json::Value as JsonValue;
    #[cfg(feature = "docker-tests")]
    use std::collections::HashMap;

    /// A create answered without a usable address (the agent's last inspect
    /// failed, or it reported an empty one) keeps the stored address and
    /// where it stands: a heartbeat report made before it cannot replace
    /// it afterwards. One answered with an address stores both together.
    #[test]
    fn a_create_without_an_address_keeps_the_stored_address_and_its_order() {
        use temps_service_protocol::{ObservationOrder, ObservationStamp};
        let stamp = |seq| {
            ObservationOrder::Stamped(ObservationStamp {
                boot: "test-agent-boot".to_string(),
                seq,
            })
        };
        let stored = || {
            HashMap::from([
                ("compute_ip".to_string(), serde_json::json!("10.0.4.254")),
                (
                    "compute_ip_observed".to_string(),
                    serde_json::json!("test-agent-boot/3"),
                ),
                ("port".to_string(), serde_json::json!("5432")),
            ])
        };
        let without_address = || {
            HashMap::from([
                ("port".to_string(), "5433".to_string()),
                ("container_id".to_string(), "recreated".to_string()),
            ])
        };

        for observed in [None, Some(stamp(4))] {
            let mut parameters = stored();
            ExternalServiceManager::merge_created_parameters(
                &mut parameters,
                without_address(),
                observed.as_ref(),
            );
            assert_eq!(parameters["compute_ip"], "10.0.4.254", "{observed:?}");
            assert_eq!(
                parameters["compute_ip_observed"], "test-agent-boot/3",
                "{observed:?}"
            );
            assert_eq!(parameters["port"], "5433", "{observed:?}");
        }

        let mut parameters = stored();
        let mut with_address = without_address();
        with_address.insert("compute_ip".to_string(), "10.0.4.251".to_string());
        ExternalServiceManager::merge_created_parameters(
            &mut parameters,
            with_address,
            Some(&stamp(4)),
        );
        assert_eq!(parameters["compute_ip"], "10.0.4.251");
        assert_eq!(parameters["compute_ip_observed"], "test-agent-boot/4");
    }

    fn guard_error(restored: bool) -> EngineError {
        crate::externalsvc::recreate_guard::RecreateGuardError::DataNotPreserved {
            engine: crate::externalsvc::recreate_guard::ManagedEngine::Postgres,
            service: "app".into(),
            container: "postgres-app".into(),
            operation: "a test".into(),
            reason: "identity changed".into(),
            rollback: "rollback note".into(),
            original_in_place: restored,
        }
        .into()
    }

    #[test]
    fn a_worker_redis_gets_the_password_a_local_one_would_generate() {
        for service_type in [ServiceType::Redis, ServiceType::Kv] {
            let generated = remote_generated_secrets(&service_type, &HashMap::new());
            assert_eq!(generated.len(), 1, "{service_type}");
            let (key, password) = &generated[0];
            assert_eq!(*key, "password");
            assert_eq!(password.len(), 16);
            assert!(password.chars().all(|c| c.is_ascii_alphanumeric()));

            // The container is created with it.
            let mut parameters = HashMap::from([(key.to_string(), password.clone())]);
            parameters.insert(
                "docker_image".into(),
                "gotempsh/redis-walg:8-bookworm".into(),
            );
            let request = ExternalServiceManager::remote_create_params(
                7,
                "cache",
                &service_type,
                &parameters,
                false,
            )
            .expect("a create request");
            let command = request.command.unwrap_or_default();
            let at = command
                .iter()
                .position(|arg| arg == "--requirepass")
                .expect("the server requires the password");
            assert_eq!(command.get(at + 1), Some(password));
        }
        // A given password is kept, and other engines generate nothing here.
        let given = HashMap::from([("password".to_string(), "chosen".to_string())]);
        assert!(remote_generated_secrets(&ServiceType::Redis, &given).is_empty());
        for service_type in [
            ServiceType::Postgres,
            ServiceType::Mongodb,
            ServiceType::Mariadb,
        ] {
            assert!(remote_generated_secrets(&service_type, &HashMap::new()).is_empty());
        }
    }

    #[test]
    fn an_initialization_keeps_the_guard_verdict_typed() {
        for restored in [true, false] {
            let error =
                ExternalServiceManager::initialization_failure(7, "app", guard_error(restored), "");
            assert!(
                ExternalServiceManager::is_recreate_guard_verdict(&error),
                "restored={restored}: {error:?}"
            );
            assert!(error.to_string().contains("postgres-app"), "{error}");
        }
        let refusal = ExternalServiceManager::initialization_failure(
            7,
            "app",
            crate::externalsvc::recreate_guard::RecreateGuardError::DataInContainerLayer {
                engine: crate::externalsvc::recreate_guard::ManagedEngine::Postgres,
                service: "app".into(),
                container: "postgres-app".into(),
                operation: "a test".into(),
                data_dir: "/data".into(),
            }
            .into(),
            "",
        );
        assert!(matches!(
            refusal,
            ExternalServiceError::DataSafetyRefusal { service_id: 7, .. }
        ));
        assert!(ExternalServiceManager::is_recreate_guard_verdict(&refusal));

        let other = ExternalServiceManager::initialization_failure(
            7,
            "app",
            EngineError::failed("app", "container exited"),
            "Failed to start service: ",
        );
        assert!(!ExternalServiceManager::is_recreate_guard_verdict(&other));
        assert!(matches!(
            other,
            ExternalServiceError::InitializationFailed { id: 7, ref reason }
                if reason.starts_with("Failed to start service: ")
        ));
    }

    #[test]
    fn a_failed_start_after_a_guard_error_is_never_retried_by_reinitialising() {
        // Whether or not the rollback completed, the guard's verdict is
        // returned as the start failure instead of recreating again.
        for restored in [true, false] {
            let failure =
                ExternalServiceManager::guard_failure_for_start(7, "app", &guard_error(restored));
            assert!(
                matches!(
                    failure,
                    Some(ExternalServiceError::StartFailed { id: 7, ref reason })
                        if reason.contains("postgres-app")
                ),
                "restored={restored}: {failure:?}"
            );
        }
    }

    /// The fallback re-runs `start`, so a missing imported container fails
    /// twice with the same engine error: the client gets its 404, not a 500.
    #[test]
    fn a_missing_imported_container_stays_a_404_when_the_start_fallback_fails() {
        let start_error = EngineError::not_found("app", "Imported container 'pg' not found");
        let init_err = ExternalServiceError::from_engine(
            7,
            EngineError::not_found("app", "Imported container 'pg' not found"),
            |reason| ExternalServiceError::InternalError { reason },
        );

        let failure = ExternalServiceManager::start_fallback_failure(7, &start_error, init_err);

        assert!(
            matches!(
                failure,
                ExternalServiceError::Engine {
                    service_id: Some(7),
                    ..
                }
            ),
            "{failure:?}"
        );
        let problem =
            crate::handlers::handlers::external_service_problem(&failure, "generic".to_string());
        assert_eq!(problem.status_code, axum::http::StatusCode::NOT_FOUND);
    }

    #[test]
    fn a_server_side_failure_in_the_start_fallback_reports_both_failures() {
        let start_error = EngineError::failed("app", "container would not start");
        let init_err = ExternalServiceError::InternalError {
            reason: "docker refused the create".to_string(),
        };

        let failure = ExternalServiceManager::start_fallback_failure(7, &start_error, init_err);

        assert!(
            matches!(
                failure,
                ExternalServiceError::StartFailed { id: 7, ref reason }
                    if reason.contains("container would not start")
                        && reason.contains("docker refused the create")
            ),
            "{failure:?}"
        );
    }

    /// Overrides that could not be applied leave the original running; the
    /// start reports it (409) instead of re-initialising, which would try
    /// the same replacement again and then report success.
    #[test]
    fn unapplied_environment_overrides_are_final_on_start() {
        let error = EngineError::EnvOverridesNotApplied {
            service: "cache".to_string(),
            container: "redis-cache".to_string(),
            reason: "image redis:8 could not be pulled".to_string(),
        };
        let failure = ExternalServiceManager::guard_failure_for_start(7, "cache", &error)
            .expect("unapplied overrides are final");
        let problem =
            crate::handlers::handlers::external_service_problem(&failure, "generic".to_string());
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        assert!(failure.to_string().contains("redis-cache"), "{failure}");
    }

    /// An edited host port that was not applied leaves the original on its
    /// previous port; the start reports it (409, naming both ports) instead
    /// of re-initialising, which would try the same replacement again.
    #[test]
    fn an_unapplied_host_port_is_final_on_start() {
        let error = EngineError::HostPortNotApplied {
            service: "orders".to_string(),
            container: "postgres-orders".to_string(),
            ports: "host port for 5432/tcp is 5433, not 5599".to_string(),
            reason: "replacing the container was refused to keep its data".to_string(),
        };
        let failure = ExternalServiceManager::guard_failure_for_start(7, "orders", &error)
            .expect("an unapplied host port is final");
        let problem =
            crate::handlers::handlers::external_service_problem(&failure, "generic".to_string());
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        let message = failure.to_string();
        assert!(
            message.contains("orders") && message.contains("5433") && message.contains("5599"),
            "{message}"
        );
        assert!(
            ExternalServiceManager::is_recreate_guard_verdict(&failure),
            "never re-initialised over"
        );
    }

    #[test]
    fn a_failed_start_without_a_guard_error_may_fall_back_to_reinitialising() {
        let other = EngineError::failed("app", "container is missing");
        assert!(ExternalServiceManager::guard_failure_for_start(7, "app", &other).is_none());
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_stop_and_start_service() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let random_unused_port = get_unused_port();
        // Create a service first. Postgres requires database/username/password
        // at the parameter-validation layer (parameter_strategies), so they
        // must be present even when the test only cares about lifecycle.
        let mut params = HashMap::new();
        params.insert(
            "database".to_string(),
            JsonValue::String("testdb".to_string()),
        );
        params.insert(
            "username".to_string(),
            JsonValue::String("testuser".to_string()),
        );
        params.insert(
            "password".to_string(),
            JsonValue::String("testpass".to_string()),
        );
        params.insert(
            "port".to_string(),
            JsonValue::String(random_unused_port.to_string()),
        );
        params.insert(
            "host".to_string(),
            JsonValue::String("localhost".to_string()),
        );

        let request = CreateExternalServiceRequest {
            name: "test-stop-start".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: params,
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        };

        let service = manager.create_service(request).await.unwrap();
        let service_id = service.id;

        // Stop the service
        let stopped_service = manager.stop_service(service_id).await;
        assert!(stopped_service.is_ok());
        assert_eq!(stopped_service.unwrap().status, "stopped");

        // Start the service
        let started_service = manager.start_service(service_id).await;
        assert!(started_service.is_ok());
        assert_eq!(started_service.unwrap().status, "running");

        // Cleanup
        let _ = manager.delete_service(service_id).await;
    }

    #[tokio::test]
    async fn a_stop_waits_for_a_start_or_recreate_holding_the_service_lock() {
        let row = encrypted_service_model(7, serde_json::json!({}));
        let db = std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // The service, no other service by its name, then the
                // service again for each later read.
                .append_query_results([vec![row.clone()], vec![]])
                .append_query_results(vec![vec![row]; 6])
                .into_connection(),
        );
        let manager = std::sync::Arc::new(control_plane_manager_with_db(db));
        // As Apply now (or a start) holds it while it recreates the container.
        let lock = manager.service_tls_locks.for_service(7).await;
        let held = lock.lock().await;

        let stopping = tokio::spawn({
            let manager = manager.clone();
            async move { manager.stop_service(7).await }
        });
        let mut stopping = std::pin::pin!(stopping);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut stopping)
                .await
                .is_err(),
            "the stop ran while the service's lock was held"
        );

        drop(held);
        // Finishes once the lock is free; how it ends (no Docker here) is
        // not what this checks.
        tokio::time::timeout(std::time::Duration::from_secs(10), stopping)
            .await
            .expect("the stop goes on once the lock is released")
            .expect("the stop task does not panic")
            .ok();
    }

    /// An update reads, merges and saves the parameters under the service's
    /// lock, not only while it applies them: a second update saved while the
    /// first one's container was still being replaced used to be overwritten
    /// by the port the first one's `init` inferred. Here the update would be
    /// refused at once (port out of range) if it read before taking the lock.
    #[tokio::test]
    async fn an_update_waits_for_the_service_lock_before_it_reads_anything() {
        let row = encrypted_service_model(7, serde_json::json!({}));
        let db = std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // No upgrade is running.
                .append_query_results(
                    [Vec::<temps_entities::postgres_major_upgrades::Model>::new()],
                )
                .append_query_results([vec![row.clone()], vec![]])
                .append_query_results(vec![vec![row]; 6])
                .into_connection(),
        );
        let manager = std::sync::Arc::new(control_plane_manager_with_db(db));
        // As another update (or a start) holds it while it replaces the
        // container.
        let lock = manager.service_tls_locks.for_service(7).await;
        let held = lock.lock().await;

        let updating = tokio::spawn({
            let manager = manager.clone();
            async move {
                manager
                    .update_service(
                        7,
                        crate::services::UpdateExternalServiceRequest {
                            parameters: HashMap::from([(
                                "port".to_string(),
                                serde_json::json!("99999"),
                            )]),
                            name: None,
                            docker_image: None,
                        },
                    )
                    .await
            }
        });
        let mut updating = std::pin::pin!(updating);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut updating)
                .await
                .is_err(),
            "the update read the service while its lock was held"
        );

        drop(held);
        let refused = tokio::time::timeout(std::time::Duration::from_secs(10), updating)
            .await
            .expect("the update goes on once the lock is released")
            .expect("the update task does not panic");
        assert!(
            matches!(
                refused,
                Err(ExternalServiceError::ParameterValidationFailed { service_id: 7, .. })
            ),
            "{refused:?}"
        );
    }

    /// A port edit sent while a major upgrade runs is refused before it is
    /// saved: it used to be stored, then refused when applied, and the
    /// upgrade's own write put the old port back.
    #[tokio::test]
    async fn an_update_during_a_major_upgrade_saves_nothing() {
        let now = chrono::Utc::now();
        let running = temps_entities::postgres_major_upgrades::Model {
            id: 3,
            service_id: 7,
            from_version: "17".to_string(),
            to_version: "18".to_string(),
            from_image: "postgres:17".to_string(),
            to_image: "postgres:18".to_string(),
            status: "running".to_string(),
            phase: "dump".to_string(),
            pre_upgrade_backup_id: None,
            log_id: "upgrade-log".to_string(),
            rollback_volume_name: None,
            rollback_volume_expires_at: None,
            error_message: None,
            attempt: 1,
            started_at: Some(now),
            finished_at: None,
            created_by: 1,
            created_at: now,
        };
        let db = std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![running]])
                .into_connection(),
        );
        let manager = control_plane_manager_with_db(db.clone());

        let refused = manager
            .update_service(
                7,
                crate::services::UpdateExternalServiceRequest {
                    parameters: HashMap::from([("port".to_string(), serde_json::json!("5599"))]),
                    name: None,
                    docker_image: None,
                },
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(ExternalServiceError::UpgradeInProgress {
                    id: 7,
                    upgrade_id: 3,
                    ..
                })
            ),
            "{refused:?}"
        );
        drop(manager);
        let Ok(db) = std::sync::Arc::try_unwrap(db) else {
            panic!("the manager no longer holds the connection");
        };
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1, "only the upgrade lookup ran: {log:?}");
    }

    /// An image upgrade stores its snapshot of every parameter, so it reads
    /// them under the service's lock too: a port edit applied while the
    /// upgrade pulled its image used to be written back to the old port. With
    /// no rows to read, an upgrade that read before taking the lock would
    /// fail at once.
    #[tokio::test]
    async fn an_upgrade_waits_for_the_service_lock_before_it_reads_anything() {
        let db = std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let manager = std::sync::Arc::new(control_plane_manager_with_db(db));
        // As an update (or a start) holds it while it replaces the container.
        let lock = manager.service_tls_locks.for_service(7).await;
        let held = lock.lock().await;

        let upgrading = tokio::spawn({
            let manager = manager.clone();
            async move {
                manager
                    .upgrade_service(7, "redis:8-alpine".to_string())
                    .await
            }
        });
        let mut upgrading = std::pin::pin!(upgrading);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut upgrading)
                .await
                .is_err(),
            "the upgrade read the service while its lock was held"
        );
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(10), upgrading)
            .await
            .expect("the upgrade goes on once the lock is released")
            .expect("the upgrade task does not panic")
            .ok();
    }

    /// Review of #2555: an edit authorized through a project, then queued
    /// behind a start, used to go ahead after that project was unlinked. The
    /// caller's access is checked once the lock is held, and a caller who
    /// lost it changes nothing: nothing is read (the database has no rows
    /// to give) and the check's own error is returned.
    #[tokio::test]
    async fn a_queued_change_rechecks_access_once_the_lock_is_free() {
        let db = std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let manager = std::sync::Arc::new(control_plane_manager_with_db(db));
        let lock = manager.service_tls_locks.for_service(7).await;
        let held = lock.lock().await;

        let checked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let updating = tokio::spawn({
            let manager = manager.clone();
            let checked = checked.clone();
            async move {
                manager
                    .update_service_if(
                        7,
                        crate::services::UpdateExternalServiceRequest {
                            parameters: HashMap::from([(
                                "port".to_string(),
                                serde_json::json!("6390"),
                            )]),
                            name: None,
                            docker_image: None,
                        },
                        || async move {
                            checked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Err::<(), _>("project 99 was unlinked")
                        },
                    )
                    .await
            }
        });
        let upgrading = tokio::spawn({
            let manager = manager.clone();
            let checked = checked.clone();
            async move {
                manager
                    .upgrade_service_if(7, "redis:8-alpine".to_string(), || async move {
                        checked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Err::<(), _>("project 99 was unlinked")
                    })
                    .await
            }
        });
        // A resource-limit change waits on the same lock and can replace the
        // container (a shared-memory change): it is rechecked the same way.
        let limiting = tokio::spawn({
            let manager = manager.clone();
            let checked = checked.clone();
            async move {
                manager
                    .update_service_resource_limits_if(
                        7,
                        crate::externalsvc::ServiceResourceLimits {
                            memory_mb: Some(512),
                            shm_size_mb: Some(256),
                            ..Default::default()
                        },
                        || async move {
                            checked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Err::<(), _>("project 99 was unlinked")
                        },
                    )
                    .await
            }
        });
        // So do a start and a stop: a key revoked while they wait starts
        // or stops nothing.
        let starting = tokio::spawn({
            let manager = manager.clone();
            let checked = checked.clone();
            async move {
                manager
                    .start_service_if(7, || async move {
                        checked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Err::<(), _>("project 99 was unlinked")
                    })
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            checked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "access is checked only once the change no longer waits"
        );

        drop(held);
        let updated = tokio::time::timeout(std::time::Duration::from_secs(10), updating)
            .await
            .expect("the update goes on once the lock is released")
            .expect("the update task does not panic");
        assert!(
            matches!(updated, Err("project 99 was unlinked")),
            "{updated:?}"
        );
        let upgraded = tokio::time::timeout(std::time::Duration::from_secs(10), upgrading)
            .await
            .expect("the upgrade goes on once the lock is released")
            .expect("the upgrade task does not panic");
        assert!(
            matches!(upgraded, Err("project 99 was unlinked")),
            "{upgraded:?}"
        );
        let limited = tokio::time::timeout(std::time::Duration::from_secs(10), limiting)
            .await
            .expect("the resource change goes on once the lock is released")
            .expect("the resource change task does not panic");
        assert!(
            matches!(limited, Err("project 99 was unlinked")),
            "nothing is read, saved or applied for a caller who lost access: {limited:?}"
        );
        let started = tokio::time::timeout(std::time::Duration::from_secs(10), starting)
            .await
            .expect("the start goes on once the lock is released")
            .expect("the start task does not panic");
        assert!(
            matches!(started, Err("project 99 was unlinked")),
            "nothing is read or started for a caller who lost access: {started:?}"
        );
        assert_eq!(checked.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    /// Review of #2555: a stop queued behind a start or recreate of the
    /// service ran after its caller lost access (an API key disabled, a
    /// project unlinked). It is checked once it holds the service's lock,
    /// before the container is touched.
    #[tokio::test]
    async fn a_queued_stop_rechecks_access_once_the_lock_is_free() {
        let service = encrypted_service_model(7, serde_json::json!({}));
        // The service, and no other service with its name.
        let manager = std::sync::Arc::new(mock_service_manager(vec![vec![service], Vec::new()]));
        let lock = manager.service_tls_locks.for_service(7).await;
        let held = lock.lock().await;

        let checked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stopping = tokio::spawn({
            let manager = manager.clone();
            let checked = checked.clone();
            async move {
                manager
                    .stop_service_if(7, || async move {
                        checked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Err::<(), _>("API key 3 was disabled")
                    })
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            checked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "access is checked only once the stop no longer waits"
        );

        drop(held);
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(10), stopping)
            .await
            .expect("the stop goes on once the lock is released")
            .expect("the stop task does not panic");
        assert!(
            matches!(stopped, Err("API key 3 was disabled")),
            "{stopped:?}"
        );
        assert_eq!(checked.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn legacy_duplicate_service_cannot_stop_shared_container() {
        let existing = encrypted_service_model(17, serde_json::json!({}));
        let duplicate = encrypted_service_model(23, serde_json::json!({}));
        let manager = mock_service_manager(vec![vec![duplicate], vec![existing]]);
        let error = manager.stop_service(23).await.unwrap_err();
        assert!(matches!(
            error,
            ExternalServiceError::AmbiguousServiceName {
                service_id: 23,
                existing_service_id: 17,
                ..
            }
        ));
    }
}
