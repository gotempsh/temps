// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! PostgreSQL container lifecycle: creation, recreation, health, databases
//! and version handling.

pub use temps_providers_core::externalsvc::error::PostgresUpgradeRejected;
pub use temps_providers_core::externalsvc::naming::{
    postgres_container_name, postgres_healthcheck_cmd,
};

use super::*;
use crate::externalsvc::port_util::{find_available_port_async, is_port_conflict_error};
use crate::externalsvc::server_tls::ServerTlsMode;
use crate::externalsvc::{ServiceConfig, ServiceResourceLimits};
use crate::utils::ensure_network_exists;
use bollard::query_parameters::InspectContainerOptions;
use bollard::Docker;
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{error, info, warn};
use urlencoding;

/// The port PostgreSQL listens on inside its container; the host port the
/// service is configured with is published to it.
pub const POSTGRES_CONTAINER_PORT: &str = "5432/tcp";

/// Where a managed PostgreSQL container must be bound for the service to
/// answer at its stored port; nothing for an imported, operator-owned one.
fn postgres_desired_ports(config: &PostgresConfig) -> Vec<(&'static str, &str)> {
    match config.container_name {
        Some(_) => Vec::new(),
        None => vec![(POSTGRES_CONTAINER_PORT, config.port.as_str())],
    }
}

/// `HostConfig.init` for a standalone PostgreSQL container: always on.
///
/// Docker's init (tini) becomes PID 1 and reaps every process orphaned
/// inside the container -- a timed-out healthcheck, a `docker exec` whose
/// shell died first, a helper left behind by `archive_command`. Without it
/// those are reparented to the postmaster, which does not recognise them and
/// (from PostgreSQL 18, for any exit code other than 0 or 1) answers with a
/// crash restart that drops every client connection, including a running
/// WAL-G backup's. Signals are forwarded unchanged, so `docker stop` still
/// produces the image's fast shutdown.
///
/// Shared with `postgres_lifecycle` so both container-creation sites agree.
pub const POSTGRES_CONTAINER_INIT: Option<bool> = Some(true);

/// Whether a container was created without the init process
/// `POSTGRES_CONTAINER_INIT` now requires. `start()` recreates such a
/// container: `HostConfig.Init` and the healthcheck command are fixed at
/// creation, so a plain restart can never apply them.
pub(super) fn host_config_missing_init(host_config: &bollard::models::HostConfig) -> bool {
    host_config.init != POSTGRES_CONTAINER_INIT
}

/// Environment of a standalone PostgreSQL container: what Temps sets, then
/// the operator's overrides (which never name a variable Temps sets: the
/// policy refuses `POSTGRES_*` and `PG*`).
pub(crate) fn postgres_container_env(config: &PostgresConfig, pgdata_path: &str) -> Vec<String> {
    let mut env = vec![
        format!("POSTGRES_USER={}", config.username),
        format!("POSTGRES_PASSWORD={}", config.password),
        format!("POSTGRES_DB={}", config.database),
        format!("PGDATA={}", pgdata_path),
        // md5 password authentication for better compatibility
        "POSTGRES_HOST_AUTH_METHOD=md5".to_string(),
    ];
    crate::env_overrides::apply_to_container_env(&mut env, &config.env_overrides);
    env
}

impl PostgresService {
    pub(super) fn get_container_name(&self) -> String {
        postgres_container_name(&self.name)
    }

    /// The container this service actually runs in: the imported container's
    /// real name when `config.container_name` is set, otherwise the derived
    /// `postgres-{name}`. Every operation that talks to the live container
    /// (admin SQL, backup, restore, start/stop) must resolve through this,
    /// not `get_container_name()` directly, or it targets a synthesized name
    /// that doesn't exist for imported services.
    pub(super) fn get_live_container_name(&self, config: &PostgresConfig) -> String {
        config
            .container_name
            .clone()
            .unwrap_or_else(|| self.get_container_name())
    }

    pub(super) fn get_effective_address_for_environment(
        &self,
        service_config: ServiceConfig,
        execution_environment: temps_core::ExecutionEnvironment,
    ) -> Result<(String, String)> {
        let config = self.get_postgres_config(service_config)?;
        Ok(match execution_environment {
            temps_core::ExecutionEnvironment::Host => ("localhost".to_string(), config.port),
            temps_core::ExecutionEnvironment::Docker => (
                self.get_live_container_name(&config),
                POSTGRES_INTERNAL_PORT.to_string(),
            ),
        })
    }

    /// Creates and starts the PostgreSQL container, retrying with a fresh host
    /// port if the chosen one lost the race described in `port_util` docs
    /// (bindable when we checked, but taken by the time Docker actually binds
    /// it). The container name is deterministic, so a failed attempt must be
    /// removed before retrying or the next attempt's "already exists" check
    /// short-circuits without picking a new port.
    ///
    /// `config` is taken by mutable reference so a retry's port change is
    /// written back to the caller — otherwise the caller (and anything it
    /// persists to the database) keeps referencing the original port even
    /// though the container actually ended up bound to a different one.
    pub(super) async fn create_container(
        &self,
        docker: &Docker,
        config: &mut PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
    ) -> Result<()> {
        const MAX_ATTEMPTS: u32 = 3;
        let mut attempt_config = config.clone();
        for attempt in 1..=MAX_ATTEMPTS {
            match self
                .create_container_once(docker, &attempt_config, resource_limits, enable_archiving)
                .await
            {
                Ok(()) => {
                    *config = attempt_config;
                    return Ok(());
                }
                // A failed guarded recreate (an edited port it did not apply
                // included) has already put the original container back
                // under this name; removing "the failed attempt" here would
                // remove the original.
                Err(e)
                    if attempt < MAX_ATTEMPTS
                        && !matches!(
                            e,
                            EngineError::RecreateGuard(_) | EngineError::HostPortNotApplied { .. }
                        )
                        && is_port_conflict_error(&e.to_string()) =>
                {
                    warn!(
                        "Port {} for PostgreSQL container was already allocated (attempt {}/{}), retrying with a fresh port: {}",
                        attempt_config.port, attempt, MAX_ATTEMPTS, e
                    );
                    let _ = docker
                        .remove_container(
                            &self.get_container_name(),
                            Some(bollard::query_parameters::RemoveContainerOptions {
                                force: true,
                                ..Default::default()
                            }),
                        )
                        .await;
                    let base_port: u16 = attempt_config.port.parse().unwrap_or(5432);
                    if let Some(new_port) =
                        find_available_port_async(docker, base_port.wrapping_add(1)).await
                    {
                        attempt_config.port = new_port.to_string();
                    }
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("loop always returns Ok or Err before exhausting MAX_ATTEMPTS")
    }

    pub(super) async fn create_container_once(
        &self,
        docker: &Docker,
        config: &PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
    ) -> Result<()> {
        self.create_container_once_keeping_tls(
            docker,
            config,
            resource_limits,
            enable_archiving,
            None,
        )
        .await
    }

    /// [`Self::create_container_once`] for a caller that removed the
    /// container itself and read its TLS first ([`Self::installed_server_tls`]):
    /// a new container created from a config that does not say what TLS
    /// should be serves `kept_tls` again (ADR 093).
    pub(super) async fn create_container_once_keeping_tls(
        &self,
        docker: &Docker,
        config: &PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
        kept_tls: Option<&InstalledServerTls>,
    ) -> Result<()> {
        let container_name = self.get_container_name();

        // Check if container already exists
        let containers = docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "name".to_string(),
                    vec![crate::externalsvc::exact_container_name_filter(
                        &container_name,
                    )],
                )])),
                ..Default::default()
            }))
            .await?;

        if !containers.is_empty() {
            // Compare with the image reference the container was created
            // from. The list API reports an image ID instead once the tag has
            // been re-pulled to a newer digest, which used to look like an
            // image change and replaced the container on every init.
            let existing_image =
                crate::externalsvc::recreate_guard::created_image(docker, &container_name)
                    .await
                    .or_else(|| containers[0].image.clone())
                    .unwrap_or_default();

            if existing_image == config.docker_image {
                // Same image: an edited host port still calls for a new
                // container, so the service answers on the port it reports
                // (#2454). Never for an imported, operator-owned one, whose
                // lifecycle and storage are not Temps' to manage.
                let drift = match config.container_name {
                    Some(_) => None,
                    None => {
                        crate::externalsvc::checked_host_port_drift(
                            docker,
                            &self.name,
                            &container_name,
                            &[(POSTGRES_CONTAINER_PORT, &config.port)],
                        )
                        .await?
                    }
                };
                let Some(drift) = drift else {
                    info!(
                        "Container {} already exists with same image",
                        container_name
                    );
                    return Ok(());
                };
                if !crate::externalsvc::may_replace_existing_container() {
                    return crate::externalsvc::leave_as_found(
                        docker,
                        &self.name,
                        &container_name,
                        &drift,
                        &postgres_desired_ports(config),
                        Some(&drift),
                    )
                    .await;
                }
                info!(
                    "Container {} has host port drift ({}), recreating it; its data volume is kept",
                    container_name, drift
                );
                // A refusal leaves the container on its old port while the
                // service is stored with the new one: an error, not success.
                let result = self
                    .recreate_container_guarded(
                        docker,
                        config,
                        resource_limits,
                        enable_archiving,
                        "applying its edited host port",
                    )
                    .await
                    .map(|_| ());
                return crate::externalsvc::finish_drift_recreate(
                    docker,
                    result,
                    &self.name,
                    &container_name,
                    Some(&drift),
                    crate::externalsvc::original_after_unapplied_port(),
                )
                .await;
            }
            if !crate::externalsvc::may_replace_existing_container() {
                return crate::externalsvc::leave_as_found(
                    docker,
                    &self.name,
                    &container_name,
                    &format!("its image is {existing_image}, not {}", config.docker_image),
                    &postgres_desired_ports(config),
                    None,
                )
                .await;
            }
            info!(
                "Container {} exists with different image ({}), recreating it with {}",
                container_name, existing_image, config.docker_image
            );
            // An edited host port in the same edit: a recreate that left the
            // original in place is that port not applied (#2555 review).
            let port_drift = match config.container_name {
                Some(_) => None,
                None => {
                    crate::externalsvc::checked_host_port_drift(
                        docker,
                        &self.name,
                        &container_name,
                        &[(POSTGRES_CONTAINER_PORT, &config.port)],
                    )
                    .await?
                }
            };
            let result = self
                .recreate_container_guarded(
                    docker,
                    config,
                    resource_limits,
                    enable_archiving,
                    "changing its image",
                )
                .await
                .map(|_| ());
            return crate::externalsvc::finish_image_recreate(
                docker,
                result,
                &self.name,
                &container_name,
                port_drift.as_deref(),
            )
            .await;
        }

        info!("Pulling PostgreSQL image {}", config.docker_image);
        crate::utils::pull_image_with_retry(docker, &config.docker_image, None)
            .await
            .map_err(|e| EngineError::failed(&self.name, e))?;
        let kept_tls = kept_tls.filter(|_| config.server_tls_mode.is_none());
        self.create_fresh_container(docker, config, resource_limits, enable_archiving, kept_tls)
            .await
    }

    /// The storage a container created from `config` mounts, for
    /// [`recreate_guard`](crate::externalsvc::recreate_guard).
    pub(super) fn replacement_storage(
        &self,
        config: &PostgresConfig,
    ) -> Result<crate::externalsvc::recreate_guard::ReplacementStorage> {
        Ok(crate::externalsvc::recreate_guard::ReplacementStorage {
            data_dir: Self::get_pgdata_path(&config.docker_image)?,
            mounts: vec![crate::externalsvc::recreate_guard::PlannedMount {
                volume: postgres_volume_names(&self.name)[0].clone(),
                target: "/var/lib/postgresql".to_string(),
            }],
        })
    }

    /// Replace this managed service's existing container with one built from
    /// `config`, through the shared guard: refuse unless the new container
    /// mounts the same data, keep the old one until the new one is verified
    /// to hold the same cluster, and roll back otherwise. Returns whether a
    /// container was actually replaced.
    pub(super) async fn recreate_container_guarded(
        &self,
        docker: &Docker,
        config: &PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
        operation: &str,
    ) -> Result<crate::externalsvc::recreate_guard::RecreateReport> {
        if let Some(imported) = &config.container_name {
            return Err(EngineError::conflict(&self.name, format!("Refusing to recreate imported PostgreSQL container '{}' of service '{}' ({}): \
                 Temps does not manage its lifecycle or storage. Nothing was changed",
                imported,
                self.name,
                operation)));
        }
        let container_name = self.get_container_name();
        let replacement = self.replacement_storage(config)?;
        // Pull while the original still serves: a pull failure must not
        // cost any downtime.
        info!("Pulling PostgreSQL image {}", config.docker_image);
        crate::utils::pull_image_with_retry(docker, &config.docker_image, None)
            .await
            .map_err(|e| EngineError::failed(&self.name, e))?;
        let report = crate::externalsvc::recreate_guard::recreate_preserving_data_from(
            crate::externalsvc::recreate_guard::RecreateRequest {
                docker,
                engine: crate::externalsvc::recreate_guard::ManagedEngine::Postgres,
                service_name: &self.name,
                container_name: &container_name,
                replacement,
                operation,
            },
            |original| async move {
                // ADR 093: a config that does not say what TLS should be
                // (built from stored parameters, e.g. by a backup enabling
                // WAL archiving) keeps what the container being replaced
                // serves. Read inside the guard's turn, so a TLS change that
                // replaced the container meanwhile is what is kept, and its
                // certificate stays on the data volume the guard requires
                // the replacement to mount.
                let kept_tls = match original {
                    Some(original) if config.server_tls_mode.is_none() => {
                        self.installed_server_tls(docker, &original.id).await?
                    }
                    _ => None,
                };
                self.create_fresh_container(
                    docker,
                    config,
                    resource_limits,
                    enable_archiving,
                    kept_tls.as_ref(),
                )
                .await
            },
        )
        .await?;
        Ok(report)
    }

    /// The TLS a managed container serves, read from how it was created.
    /// `Ok(None)` when it serves none or no longer exists. Any other failure
    /// to inspect it is an error: guessing "no TLS" would replace a container
    /// that serves TLS with one that does not.
    pub(super) async fn installed_server_tls(
        &self,
        docker: &Docker,
        container: &str,
    ) -> Result<Option<InstalledServerTls>> {
        match docker
            .inspect_container(
                container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => {
                let config = info.config.unwrap_or_default();
                Ok(installed_server_tls(
                    config.cmd.as_deref().unwrap_or_default(),
                    config.labels.as_ref(),
                ))
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(e) => Err(EngineError::failed(
                &self.name,
                format!(
                    "could not read the server TLS of PostgreSQL container '{container}' \
                     before replacing it, so it was not replaced: {e}"
                ),
            )),
        }
    }

    /// Pull, create, start and wait for a new container. The caller has made
    /// sure no container with this name exists. `kept_tls` is the TLS of the
    /// container this one replaces, served again when `config` does not say.
    async fn create_fresh_container(
        &self,
        docker: &Docker,
        config: &PostgresConfig,
        resource_limits: &ServiceResourceLimits,
        enable_archiving: bool,
        kept_tls: Option<&InstalledServerTls>,
    ) -> Result<()> {
        let container_name = self.get_container_name();
        let volume_name = format!("{}_data", container_name);
        docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(volume_name.clone()),
                ..Default::default()
            })
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to create volume {}: {:?}", volume_name, e),
                )
            })?;
        info!("Created or reused volume {}", volume_name);

        let service_label_key = format!("{}service_type", temps_core::DOCKER_LABEL_PREFIX);
        let name_label_key = format!("{}service_name", temps_core::DOCKER_LABEL_PREFIX);

        let mut container_labels = HashMap::from([
            (service_label_key, "postgres".to_string()),
            (name_label_key, self.name.to_string()),
            crate::env_overrides::container_label(&config.env_overrides),
        ]);

        // ADR 093: install the server certificate before the server that
        // reads it starts. A mode that asks for TLS without material comes
        // from a lifecycle path that does not carry it; the container is then
        // created without TLS (plaintext is accepted in every supported mode)
        // and the service's TLS status reports it as not active.
        let server_tls = config.effective_server_tls();
        if let Some(material) = server_tls {
            crate::externalsvc::server_tls::install_tls_directory(
                docker,
                standalone_server_tls_target(&self.name, &config.docker_image, &volume_name),
                material,
            )
            .await
            .map_err(|e| EngineError::failed(&self.name, e.to_string()))?;
            container_labels.insert(
                crate::externalsvc::server_tls::SERVER_TLS_FINGERPRINT_LABEL.to_string(),
                material.fingerprint_sha256.clone(),
            );
            info!(
                service = %self.name,
                fingerprint = %material.fingerprint_sha256,
                "Installed server TLS certificate for PostgreSQL container {}",
                container_name
            );
        } else if let Some(kept) = kept_tls {
            if let Some(fingerprint) = &kept.fingerprint_sha256 {
                container_labels.insert(
                    crate::externalsvc::server_tls::SERVER_TLS_FINGERPRINT_LABEL.to_string(),
                    fingerprint.clone(),
                );
            }
            info!(
                service = %self.name,
                fingerprint = ?kept.fingerprint_sha256,
                "Keeping the installed server TLS certificate for replacement PostgreSQL container {}",
                container_name
            );
        } else if config
            .server_tls_mode
            .is_some_and(ServerTlsMode::offers_tls)
            && config.container_name.is_none()
        {
            warn!(
                service = %self.name,
                mode = ?config.server_tls_mode,
                "PostgreSQL service asks for server TLS but no certificate was supplied; \
                 creating container {} without TLS",
                container_name
            );
        }

        // Determine PGDATA path based on docker image
        let pgdata_path = Self::get_pgdata_path(&config.docker_image).map_err(|e| {
            EngineError::failed(
                &self.name,
                format!("Failed to determine PGDATA path: {}", e),
            )
        })?;

        let env_vars = postgres_container_env(config, &pgdata_path);

        let mut host_config = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding(
                POSTGRES_CONTAINER_PORT,
                &config.port,
            )),
            mounts: Some(vec![bollard::models::Mount {
                // Always mount at /var/lib/postgresql - PGDATA env var controls subdirectory
                target: Some(POSTGRES_VOLUME_MOUNT.to_string()),
                source: Some(volume_name),
                typ: Some(bollard::models::MountType::VOLUME),
                ..Default::default()
            }]),
            log_config: Some(crate::utils::default_service_log_config()),
            // Security hardening for service containers
            security_opt: Some(vec!["no-new-privileges:true".to_string()]),
            pids_limit: Some(512),
            init: POSTGRES_CONTAINER_INIT,
            ..Default::default()
        };
        resource_limits.apply_to_host_config(&mut host_config);
        // The cluster resolver, so WAL-G reaches a managed store on a worker
        // by its overlay name; Docker's embedded DNS when there is none.
        temps_providers_core::cluster_dns::apply_to_host_config(
            &mut host_config,
            temps_providers_core::cluster_dns::local_container_dns(),
        );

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
            exposed_ports: Some(Vec::from(["5432/tcp".to_string()])),
            env: Some(env_vars),
            labels: Some(container_labels),
            // archive_mode is computed from on-disk truth, not stored state:
            // `/var/lib/postgresql/walg.env` exists on the volume iff WAL-G
            // archiving has been configured for this service. The
            // reconcile-on-start path in `start()` recomputes and recreates
            // the container if this value drifts. This makes the bad combo
            // (archive_mode=on, archive_command='') unrepresentable for any
            // service that's been Stop+Start'd at least once.
            cmd: Some(postgres_container_cmd_serving(
                config,
                enable_archiving,
                server_tls.is_some() || kept_tls.is_some(),
            )),
            host_config: Some(bollard::models::HostConfig {
                restart_policy: Some(bollard::models::RestartPolicy {
                    name: Some(bollard::models::RestartPolicyNameEnum::ALWAYS),
                    maximum_retry_count: None,
                }),
                ..host_config
            }),
            networking_config,
            // Without -d, pg_isready (via libpq) defaults the target
            // database to the username being checked. The hardcoded
            // "postgres" here was wrong for any service with a non-default
            // username/database (e.g. username="appuser", database="appdb")
            // — the postmaster would receive a connection attempt for a
            // role/database that doesn't exist, logging a FATAL on every
            // check forever. pg_isready still reports healthy either way
            // (the server did respond), so this was invisible in the UI,
            // just a permanent log-spam leak. Use the real configured
            // username/database instead.
            healthcheck: Some(
                temps_providers_core::healthcheck::managed_health_config(
                    docker,
                    temps_providers_core::externalsvc::recreate_guard::ManagedEngine::Postgres,
                    &container_name,
                    postgres_healthcheck_cmd(&config.username, &config.database),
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
                    format!("Failed to create PostgreSQL container: {}", e),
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
                            format!("Failed to create PostgreSQL container: {}", e),
                        )
                    })?
                    .id
            }
        };

        // A restore whose store is on another node: the container joins the
        // overlay before it starts, as a container rebuilt after the data
        // swap starts straight into recovery, which fetches WAL from there.
        self.attach_restore_network(&container_name).await?;

        docker
            .start_container(
                &container_id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to start PostgreSQL container: {}", e),
                )
            })?;
        self.await_restore_routes(&container_name).await?;

        // Wait for container to be healthy
        self.wait_for_container_health(docker, &container_id)
            .await?;

        info!("PostgreSQL container {} created and started", container_id);
        Ok(())
    }

    /// Returns true when the running container's CMD specifies an
    /// `archive_mode` value that disagrees with what we'd emit now.
    /// Returns false when the value matches OR when we can't determine it
    /// (don't recreate on inspection failure — stability over correctness
    /// for this branch).
    pub(super) async fn container_cmd_archive_mode_differs(
        &self,
        container: &bollard::models::ContainerSummary,
        desired: bool,
    ) -> bool {
        let id = match container.id.as_deref() {
            Some(id) => id,
            None => return false,
        };
        let info = match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(i) => i,
            Err(_) => return false,
        };
        let cmd = info
            .config
            .as_ref()
            .and_then(|c| c.cmd.as_ref())
            .map(|v| v.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();

        // Find `archive_mode=<value>` token.
        let actual_on = cmd.iter().any(|tok| {
            let t = tok.trim();
            t.eq_ignore_ascii_case("archive_mode=on")
                || t.eq_ignore_ascii_case("archive_mode=always")
        });
        let actual_off = cmd
            .iter()
            .any(|tok| tok.trim().eq_ignore_ascii_case("archive_mode=off"));

        if !actual_on && !actual_off {
            // Container predates our CMD-baking — don't recreate.
            return false;
        }
        let actual = actual_on; // true = on, false = off
        actual != desired
    }

    /// Whether the container's `shared_preload_libraries` CMD flag disagrees
    /// with what this image now requires (see
    /// `shared_preload_libraries_for_image`).
    ///
    /// Without this check, `start()`'s drift-reconciliation only looked at
    /// `archive_mode` — a plain restart of a container created before the
    /// `pg_stat_statements` CMD flag existed (or with a stale library list)
    /// would never pick up the correct flag, since the container was never
    /// recreated, only started. `enable_pg_stat_statements` in
    /// `pg_stat_statements.rs` relies on this drift check via its stop+start
    /// call to actually recreate the container with the right CMD.
    pub(super) async fn container_cmd_shared_preload_libraries_differs(
        &self,
        container: &bollard::models::ContainerSummary,
        desired: &str,
    ) -> bool {
        let id = match container.id.as_deref() {
            Some(id) => id,
            None => return false,
        };
        let info = match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(i) => i,
            Err(_) => return false,
        };
        let cmd = info
            .config
            .as_ref()
            .and_then(|c| c.cmd.as_ref())
            .map(|v| v.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();

        let actual = cmd
            .iter()
            .find_map(|tok| tok.trim().strip_prefix("shared_preload_libraries="));

        match actual {
            Some(actual) => {
                // Order-insensitive compare — "timescaledb,pg_stat_statements"
                // and "pg_stat_statements,timescaledb" are equivalent.
                let mut actual_libs: Vec<&str> = actual.split(',').map(str::trim).collect();
                let mut desired_libs: Vec<&str> = desired.split(',').map(str::trim).collect();
                actual_libs.sort_unstable();
                desired_libs.sort_unstable();
                actual_libs != desired_libs
            }
            // No flag at all predates pg_stat_statements support — drift.
            None => true,
        }
    }

    /// Whether the container predates `POSTGRES_CONTAINER_INIT` and still
    /// runs the postmaster as PID 1. Returns false when it can't be
    /// determined, like the CMD drift checks above.
    pub(super) async fn container_missing_init(
        &self,
        container: &bollard::models::ContainerSummary,
    ) -> bool {
        let id = match container.id.as_deref() {
            Some(id) => id,
            None => return false,
        };
        match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info
                .host_config
                .as_ref()
                .is_some_and(host_config_missing_init),
            Err(_) => false,
        }
    }

    /// Whether the container was created without the cluster resolver this
    /// host now has (see `temps_providers_core::cluster_dns`). Returns false
    /// when it can't be determined, like the drift checks above.
    pub(super) async fn container_missing_cluster_resolver(
        &self,
        container: &bollard::models::ContainerSummary,
    ) -> bool {
        let Some(dns) = temps_providers_core::cluster_dns::local_container_dns() else {
            return false;
        };
        let Some(id) = container.id.as_deref() else {
            return false;
        };
        match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info.host_config.as_ref().is_some_and(|host_config| {
                temps_providers_core::cluster_dns::missing_resolver(host_config, Some(&dns))
            }),
            Err(_) => false,
        }
    }

    /// Whether the container's TLS setup disagrees with `desired`: TLS is on
    /// in its CMD but should be off, or should be on (with this certificate)
    /// and is not. Returns false when it can't be determined, like the CMD
    /// drift checks above.
    pub(super) async fn container_server_tls_differs(
        &self,
        container: &bollard::models::ContainerSummary,
        desired: &DesiredServerTls,
    ) -> bool {
        let Some(id) = container.id.as_deref() else {
            return false;
        };
        match self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => {
                let config = info.config.unwrap_or_default();
                server_tls_drift(
                    config.cmd.as_deref().unwrap_or_default(),
                    config.labels.as_ref(),
                    desired,
                )
            }
            Err(_) => false,
        }
    }

    pub(super) async fn wait_for_container_health(
        &self,
        docker: &Docker,
        container_id: &str,
    ) -> Result<()> {
        self.wait_for_container_health_within(docker, container_id, CONTAINER_HEALTH_WAIT)
            .await
    }

    /// [`Self::wait_for_container_health`] for at most `max_wait`. A
    /// container that exits, or keeps restarting until the wait runs out
    /// (PostgreSQL refusing to start, under a restart policy), fails with
    /// its state and its last log lines, which say why.
    pub(super) async fn wait_for_container_health_within(
        &self,
        docker: &Docker,
        container_id: &str,
        max_wait: Duration,
    ) -> Result<()> {
        let mut delay = Duration::from_millis(500);
        let mut total_wait = Duration::from_secs(0);
        let max_delay = Duration::from_secs(2);
        let restarts_before =
            crate::externalsvc::restore_container_state::restart_count(docker, container_id).await;

        while total_wait < max_wait {
            let info = docker
                .inspect_container(container_id, None::<InspectContainerOptions>)
                .await?;
            if let Some(state) = info.state {
                // PostgreSQL container is considered ready if:
                // 1. It's running
                // 2. Either it has a health status of HEALTHY, or no health check is defined
                let is_running =
                    state.status == Some(bollard::models::ContainerStateStatusEnum::RUNNING);
                let health_status = state.health.as_ref().and_then(|h| h.status.as_ref());

                info!(
                    "Container {} status: running={}, health={:?}",
                    container_id, is_running, health_status
                );

                // Container is healthy if running AND (no health check defined OR health is HEALTHY)
                if is_running
                    && (health_status.is_none()
                        || health_status == Some(&bollard::models::HealthStatusEnum::HEALTHY))
                {
                    info!("Container {} is healthy", container_id);
                    return Ok(());
                }

                // If container exited or is dead, fail fast instead of waiting
                if state.status == Some(bollard::models::ContainerStateStatusEnum::EXITED)
                    || state.status == Some(bollard::models::ContainerStateStatusEnum::DEAD)
                {
                    let exit_code = state.exit_code.unwrap_or(-1);
                    let base = format!(
                        "PostgreSQL container '{container_id}' exited unexpectedly with code \
                         {exit_code}"
                    );
                    return Err(self
                        .container_health_failure(docker, container_id, restarts_before, base)
                        .await);
                }
            } else {
                info!("Container {} state is None", container_id);
            }
            sleep(delay).await;
            total_wait += delay;
            // Exponential backoff capped at max_delay to keep polling responsive
            // during Docker's health check start_period (30s)
            delay = std::cmp::min(delay.mul_f32(1.5), max_delay);
        }

        error!(
            "Container {} health check timed out after {:?}",
            container_id, total_wait
        );
        let base = format!(
            "PostgreSQL container '{container_id}' health check timed out after {}s",
            total_wait.as_secs()
        );
        Err(self
            .container_health_failure(docker, container_id, restarts_before, base)
            .await)
    }

    /// `base` with the container's state and last log lines when it is not
    /// serving: a server that refused to start says why in them.
    async fn container_health_failure(
        &self,
        docker: &Docker,
        container_id: &str,
        restarts_before: Option<i64>,
        base: String,
    ) -> EngineError {
        let report = crate::externalsvc::restore_container_state::stopped_container_report(
            docker,
            container_id,
            restarts_before,
        )
        .await;
        EngineError::failed(&self.name, container_health_message(base, report))
    }

    /// Validate that a database name is safe for use in SQL identifiers.
    /// Only allows lowercase alphanumeric characters and underscores,
    /// must start with a letter or underscore, and be <= 63 characters.
    pub(super) fn validate_database_name(name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(EngineError::invalid_value(
                "PostgreSQL",
                "Database name cannot be empty",
            ));
        }
        if name.len() > 63 {
            return Err(EngineError::invalid_value(
                "PostgreSQL",
                format!("Database name '{}' exceeds 63 character limit", name),
            ));
        }
        // Must only contain lowercase alphanumeric and underscores
        if !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(EngineError::invalid_value("PostgreSQL", format!("Database name '{}' contains invalid characters. Only lowercase alphanumeric and underscores are allowed",
                name)));
        }
        // Must not start with a digit
        if name.starts_with(|c: char| c.is_ascii_digit()) {
            return Err(EngineError::invalid_value(
                "PostgreSQL",
                format!("Database name '{}' must not start with a digit", name),
            ));
        }
        Ok(())
    }

    pub(super) async fn create_database(
        &self,
        service_config: ServiceConfig,
        name: &str,
    ) -> Result<()> {
        // Enforce strict validation on the database name to prevent SQL injection.
        // normalize_database_name() is called by callers, but we validate here as
        // defense-in-depth to ensure no unsafe name ever reaches the SQL query.
        Self::validate_database_name(name)?;

        let config: PostgresConfig = self.get_postgres_config(service_config)?;
        let connection_string = format!(
            "postgres://{}:{}@{}:{}/postgres?sslmode=disable",
            urlencoding::encode(&config.username),
            urlencoding::encode(&config.password),
            config.host,
            config.port
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(config.max_connections)
            .connect(&connection_string)
            .await
            .map_err(|e| {
                EngineError::connection(&self.name, format!("Failed to connect to postgres: {}", e))
            })?;

        // Read the owner of the database, if it exists, using a parameterized
        // query: a sandbox's database must never be handed to a deployment.
        let owner: Option<String> = sqlx::query_scalar(sandbox::DATABASE_OWNER_QUERY)
            .bind(name)
            .fetch_optional(&pool)
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to check whether database '{}' exists: {}", name, e),
                )
            })?;
        sandbox::check_deployment_database(name, owner.as_deref()).map_err(EngineError::from)?;

        if owner.is_none() {
            // CREATE DATABASE cannot use parameterized queries in PostgreSQL,
            // so we use a quoted identifier. The name has been validated above
            // to contain only [a-z0-9_] characters, making injection impossible.
            let create_db = format!("CREATE DATABASE \"{}\"", name);
            info!("Creating database: {}", name);
            sqlx::query(&create_db).execute(&pool).await.map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to create database '{}': {}", name, e),
                )
            })?;
        } else {
            info!("Database {} already exists, skipping creation", name);
        }

        Ok(())
    }

    pub(super) async fn drop_database(&self, _name: &str) -> Result<()> {
        Ok(())
    }

    /// Build the `POSTGRES_*` env vars for a given per-tenant resource name.
    /// Shared between `get_runtime_env_vars` (which also provisions the DB)
    /// and `preview_runtime_env_vars` (which doesn't).
    pub(super) fn build_runtime_env_vars(
        &self,
        service_config: ServiceConfig,
        resource_name: &str,
    ) -> Result<HashMap<String, String>> {
        let config: PostgresConfig = self.get_postgres_config(service_config)?;
        let mut env_vars = HashMap::new();

        let effective_host = self.get_live_container_name(&config);
        let effective_port = POSTGRES_INTERNAL_PORT.to_string();

        env_vars.insert("POSTGRES_DATABASE".to_string(), resource_name.to_string());
        env_vars.insert(
            "POSTGRES_URL".to_string(),
            format!(
                "postgresql://{}:{}@{}:{}/{}",
                urlencoding::encode(&config.username),
                urlencoding::encode(&config.password),
                effective_host,
                effective_port,
                resource_name
            ),
        );
        env_vars.insert("POSTGRES_HOST".to_string(), effective_host);
        env_vars.insert("POSTGRES_PORT".to_string(), effective_port);
        // `POSTGRES_DB` is the canonical name (matches the official Postgres
        // Docker image and what every app library expects). `POSTGRES_NAME`
        // is kept as a back-compat alias for older deployments that already
        // wired their app config to that key — drop it once a migration
        // window has passed.
        env_vars.insert("POSTGRES_DB".to_string(), resource_name.to_string());
        env_vars.insert("POSTGRES_NAME".to_string(), resource_name.to_string());
        env_vars.insert("POSTGRES_USER".to_string(), config.username.clone());
        env_vars.insert("POSTGRES_PASSWORD".to_string(), config.password.clone());

        Ok(env_vars)
    }

    pub fn normalize_database_name(name: &str) -> String {
        let normalized = name
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect::<String>();

        let prefixed = if normalized.chars().next().is_some_and(char::is_numeric) {
            format!("db_{}", normalized)
        } else {
            normalized
        };

        // PostgreSQL identifiers are at most 63 bytes. `is_alphanumeric` keeps
        // non-ASCII letters, so cut at the last character boundary within that
        // limit instead of mid-character (which panicked). Every name that fit
        // before is cut at the same place, so existing databases keep theirs.
        let mut end = prefixed.len().min(63);
        while !prefixed.is_char_boundary(end) {
            end -= 1;
        }
        prefixed[..end].to_string()
    }

    /// Extract PostgreSQL major version from Docker image name
    /// Examples: "gotempsh/postgres-walg:16-bookworm" -> 16, "timescale/timescaledb-ha:pg18" -> 18
    pub(super) fn extract_postgres_version(docker_image: &str) -> Result<u32> {
        // Try to extract version from image name
        if let Some(tag) = docker_image.split(':').nth(1) {
            // Handle formats like "16-alpine", "17.2-alpine", "pg17"
            let version_str = tag
                .trim_start_matches("pg")
                .split('-')
                .next()
                .and_then(|v| v.split('.').next())
                .ok_or_else(|| {
                    EngineError::engine_failure(
                        "PostgreSQL",
                        format!("Could not extract version from image: {}", docker_image),
                    )
                })?;

            version_str.parse::<u32>().map_err(|e| {
                EngineError::engine_failure(
                    "PostgreSQL",
                    format!("Failed to parse version '{}': {}", version_str, e),
                )
            })
        } else {
            Err(EngineError::invalid_value(
                "PostgreSQL",
                format!("Invalid Docker image format: {}", docker_image),
            ))
        }
    }

    /// Determine the PGDATA directory based on the docker image
    /// All PostgreSQL versions use: /var/lib/postgresql/{version}/docker
    pub(super) fn get_pgdata_path(docker_image: &str) -> Result<String> {
        let version = Self::extract_postgres_version(docker_image)?;
        Ok(format!("/var/lib/postgresql/{}/docker", version))
    }

    /// Build the `shared_preload_libraries` value for this image.
    ///
    /// `shared_preload_libraries` is a single comma-separated GUC — the last
    /// `-c shared_preload_libraries=...` flag on the command line wins, it
    /// does not merge with earlier ones. Images that require their own
    /// preload library (e.g. `timescale/timescaledb-ha` requires
    /// `timescaledb`) must have it listed alongside `pg_stat_statements`,
    /// never overwritten by it — dropping `timescaledb` here silently
    /// disables hypertables' background workers, continuous aggregates, and
    /// compression policies with no error until a Timescale feature is used.
    pub(super) fn shared_preload_libraries_for_image(docker_image: &str) -> String {
        let mut libs = Vec::new();
        if docker_image.contains("timescaledb") {
            libs.push("timescaledb");
        }
        libs.push("pg_stat_statements");
        libs.join(",")
    }

    /// Verify that a Docker image can be pulled without actually downloading the full image
    /// Attempts to pull the image - fails if it doesn't exist or cannot be accessed
    pub(super) async fn verify_image_pullable(&self, image: &str) -> Result<()> {
        info!("Attempting to pull Docker image: {}", image);

        // Try to pull the image - this will fail if it doesn't exist. Retries
        // transient stream errors so a dropped connection isn't mistaken for
        // the image genuinely being unavailable.
        match crate::utils::pull_image_with_retry(&self.docker, image, None).await {
            Ok(()) => {
                info!("Docker image {} is available and pullable", image);
                Ok(())
            }
            Err(e) => {
                error!("Failed to pull Docker image {}: {}", image, e);
                Err(EngineError::invalid_input(&self.name, format!("Cannot upgrade: Docker image '{}' is not available or cannot be pulled. Error: {}",
                    image, e)))
            }
        }
    }
}

/// How long [`PostgresService::wait_for_container_health`] waits.
const CONTAINER_HEALTH_WAIT: Duration = Duration::from_secs(90);

/// A failed health wait's message: `base`, then, for a container that is
/// not serving, its state and last log lines.
fn container_health_message(
    base: String,
    report: Option<(
        crate::externalsvc::restore_container_state::StoppedContainer,
        String,
    )>,
) -> String {
    let Some((stopped, last_logs)) = report else {
        return base;
    };
    format!(
        "{base}: the container is {}; its last log lines:\n{last_logs}",
        crate::externalsvc::restore_container_state::describe_stopped(
            &stopped.status,
            &stopped.exit_code,
            &stopped.restarts,
        )
    )
}

/// Internal port used by PostgreSQL inside the container
pub(super) const POSTGRES_INTERNAL_PORT: &str = "5432";

/// Where a standalone PostgreSQL container mounts its data volume.
pub(super) const POSTGRES_VOLUME_MOUNT: &str = "/var/lib/postgresql";

/// Directory (under [`POSTGRES_VOLUME_MOUNT`], outside PGDATA) holding the
/// server certificate and key. Outside PGDATA so base backups, restores and
/// major upgrades never copy or replace it.
pub(super) const POSTGRES_TLS_DIR_NAME: &str = "tls";

/// `-c` settings that make the server offer TLS with the installed files.
/// pg_hba is left alone: the image's `host all all all md5` rule matches TLS
/// and plaintext connections alike, which is exactly `available`.
pub(crate) fn server_tls_settings() -> [String; 3] {
    let dir = format!("{POSTGRES_VOLUME_MOUNT}/{POSTGRES_TLS_DIR_NAME}");
    [
        "ssl=on".to_string(),
        format!(
            "ssl_cert_file={dir}/{}",
            crate::externalsvc::server_tls::SERVER_CERT_FILE
        ),
        format!(
            "ssl_key_file={dir}/{}",
            crate::externalsvc::server_tls::SERVER_KEY_FILE
        ),
    ]
}

/// Where a standalone PostgreSQL container's server certificate is installed
/// in its data volume `volume` (ADR 093). Public for container builders
/// outside this crate, such as the major-upgrade adapter.
pub fn standalone_server_tls_target<'a>(
    service_name: &'a str,
    image: &'a str,
    volume: &'a str,
) -> crate::externalsvc::server_tls::TlsInstallTarget<'a> {
    crate::externalsvc::server_tls::TlsInstallTarget {
        service_name,
        image,
        volume,
        mount_target: POSTGRES_VOLUME_MOUNT,
        dir: POSTGRES_TLS_DIR_NAME,
        owner_user: "postgres",
    }
}

/// The `-c` arguments that make a standalone PostgreSQL container serve the
/// certificate installed at [`standalone_server_tls_target`].
pub fn standalone_server_tls_cmd_args() -> Vec<String> {
    server_tls_settings()
        .into_iter()
        .flat_map(|setting| ["-c".to_string(), setting])
        .collect()
}

/// The CMD of a standalone PostgreSQL container built from `config`.
///
/// archive_mode is computed from on-disk truth, not stored state:
/// `/var/lib/postgresql/walg.env` exists on the volume iff WAL-G archiving
/// has been configured for this service. The reconcile-on-start path in
/// `start()` recomputes and recreates the container if this value drifts.
/// This makes the bad combo (archive_mode=on, archive_command='')
/// unrepresentable for any service that's been Stop+Start'd at least once.
///
/// TLS settings are added only when [`PostgresConfig::effective_server_tls`]
/// has material to serve (ADR 093). Containers are built through
/// [`postgres_container_cmd_serving`], which also covers a replacement that
/// keeps an installed certificate.
#[cfg(test)]
pub(crate) fn postgres_container_cmd(
    config: &PostgresConfig,
    enable_archiving: bool,
) -> Vec<String> {
    postgres_container_cmd_serving(
        config,
        enable_archiving,
        config.effective_server_tls().is_some(),
    )
}

/// The CMD of a standalone PostgreSQL container built from `config`, with
/// the TLS settings when `serve_tls`: material is installed now, or a
/// replacement keeps the certificate already installed
/// ([`InstalledServerTls`]).
pub(crate) fn postgres_container_cmd_serving(
    config: &PostgresConfig,
    enable_archiving: bool,
    serve_tls: bool,
) -> Vec<String> {
    let mut cmd = vec![
        "postgres".to_string(),
        "-c".to_string(),
        format!("max_connections={}", config.max_connections),
        "-c".to_string(),
        "wal_level=replica".to_string(),
        "-c".to_string(),
        format!(
            "archive_mode={}",
            if enable_archiving { "on" } else { "off" }
        ),
        "-c".to_string(),
        "archive_timeout=60".to_string(),
        // Enable pg_stat_statements at provision time so the extension
        // can be created after startup. A restart (not just a reload)
        // is required to change shared_preload_libraries, so this is
        // set once at container-creation time. Existing services
        // provisioned before this change need a container restart
        // (via the restart endpoint) for the change to take effect.
        // Merged with any library the image itself requires (e.g.
        // `timescaledb`) — see `shared_preload_libraries_for_image`.
        "-c".to_string(),
        format!(
            "shared_preload_libraries={}",
            PostgresService::shared_preload_libraries_for_image(&config.docker_image)
        ),
    ];
    if serve_tls {
        cmd.extend(standalone_server_tls_cmd_args());
    }
    cmd
}

/// The server TLS a managed PostgreSQL container was created with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstalledServerTls {
    /// The certificate's fingerprint label, absent on containers created
    /// before the label existed.
    pub(crate) fingerprint_sha256: Option<String>,
}

/// Read from a container's CMD and labels: TLS is installed when the CMD
/// turns `ssl=on` with the managed certificate paths.
pub(crate) fn installed_server_tls(
    cmd: &[String],
    labels: Option<&HashMap<String, String>>,
) -> Option<InstalledServerTls> {
    let settings = server_tls_settings();
    let has = |setting: &String| cmd.iter().any(|token| token.trim() == setting);
    if !settings.iter().all(has) {
        return None;
    }
    Some(InstalledServerTls {
        fingerprint_sha256: labels
            .and_then(|labels| {
                labels.get(crate::externalsvc::server_tls::SERVER_TLS_FINGERPRINT_LABEL)
            })
            .cloned(),
    })
}

/// Whether a container with this CMD and these labels is out of step with
/// `desired`. TLS counts as on when the CMD sets `ssl=on`; an "on" container
/// is also stale when it was created with a different certificate (renewal).
pub(crate) fn server_tls_drift(
    cmd: &[String],
    labels: Option<&HashMap<String, String>>,
    desired: &DesiredServerTls,
) -> bool {
    let ssl_on = cmd
        .iter()
        .any(|token| token.trim().eq_ignore_ascii_case("ssl=on"));
    match desired {
        DesiredServerTls::Off => ssl_on,
        DesiredServerTls::On { fingerprint_sha256 } => {
            let actual = labels.and_then(|labels| {
                labels.get(crate::externalsvc::server_tls::SERVER_TLS_FINGERPRINT_LABEL)
            });
            !ssl_on || actual != Some(fingerprint_sha256)
        }
    }
}

/// Data volumes of a service named `name`, as `remove()` deletes them.
pub fn postgres_volume_names(name: &str) -> [String; 1] {
    [format!("postgres-{}_data", name)]
}

#[cfg(test)]
mod tests;
