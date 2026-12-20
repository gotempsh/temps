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

use crate::externalsvc::{EngineError, ExternalService, ServiceConfig, ServiceType};
use crate::parameter_strategies;
use crate::services::*;
use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::collections::{BTreeMap, HashMap};
use temps_entities::external_services;
use tracing::{error, info, warn};

/// The service's container as it was before it was stopped to apply the
/// stored configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OriginalContainer {
    pub(super) name: String,
    pub(super) id: String,
    pub(super) running: bool,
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
    /// recorded one of an imported service, or the engine's. `None` when
    /// there is none, or it cannot be inspected.
    pub(super) async fn original_before_apply(
        &self,
        config: &ServiceConfig,
        instance: &dyn ExternalService,
    ) -> Option<OriginalContainer> {
        let docker = self.require_docker().ok()?;
        let name = config
            .parameters
            .get("container_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| instance.get_docker_container_name());
        let info = docker
            .inspect_container(
                &name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .ok()?;
        Some(OriginalContainer {
            name,
            id: info.id.clone()?,
            running: info
                .state
                .as_ref()
                .and_then(|state| state.running)
                .unwrap_or(false),
        })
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
        self.store_inferred_parameters(service_id, instance, inferred)
            .await
            .map_err(ApplyFailure::Manager)?;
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
        instance: &dyn ExternalService,
        failure: ApplyFailure,
    ) -> ExternalServiceError {
        let service_id = service.id;
        let failure = match failure {
            ApplyFailure::Engine { error, prefix } => ApplyFailure::Engine {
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
            manager => manager,
        };
        let ports = match previous {
            Some(previous) => self.put_previous_ports_back(service_id, previous).await,
            None => PortsPutBack::NotEdited,
        };
        let lifecycle = match original.as_ref().filter(|o| o.running && !was_stopped) {
            Some(original) => {
                self.run_original_again(service, service_type, original)
                    .await
            }
            None => None,
        };
        let container = original
            .as_ref()
            .map(|original| original.name.clone())
            .unwrap_or_else(|| instance.get_docker_container_name());

        let (reason, prefix, failure) = match failure {
            ApplyFailure::Engine { error, prefix } => {
                (format!("{prefix}{error}"), prefix, Ok(*error))
            }
            ApplyFailure::Manager(error) => (error.to_string(), "", Err(error)),
        };
        match ports {
            PortsPutBack::Restored(restored) => {
                let mut reason = reason;
                if let Some(lifecycle) = &lifecycle {
                    reason.push_str("; ");
                    reason.push_str(lifecycle);
                }
                ExternalServiceError::Engine {
                    service_id: Some(service_id),
                    source: Box::new(EngineError::PortChangeRolledBack {
                        service: service.name.clone(),
                        container,
                        restored,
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
    async fn run_original_again(
        &self,
        service: &external_services::Model,
        service_type: ServiceType,
        original: &OriginalContainer,
    ) -> Option<String> {
        let service_id = service.id;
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
            Ok(()) => {
                match (
                    self.get_service(service_id).await,
                    self.get_service_parameters(service_id).await,
                ) {
                    (Ok(now), Ok(parameters)) => {
                        let parameters =
                            serde_json::Value::Object(parameters.into_iter().collect());
                        self.verify_endpoint(&now, service_type, &parameters)
                            .await
                            .map(|_| ())
                            .map_err(|verify_error| verify_error.to_string())
                    }
                    (Err(read_error), _) | (_, Err(read_error)) => Err(read_error.to_string()),
                }
            }
            Err(start_error) => Err(format!(
                "its original container '{}' could not be started again: {start_error}",
                original.name
            )),
        };
        match check {
            Ok(()) => {
                info!(
                    service_id,
                    container = %original.name,
                    "Started the original container of service {} again after its update failed",
                    service_id
                );
                None
            }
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
        warn!(
            service_id,
            status,
            reason,
            "Service {} is not confirmed running again after its update failed",
            service_id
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
                &instance,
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
                &instance,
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
                &instance,
                docker_failure(),
            )
            .await;

        restored_ports(&error);
        assert!(!started_original(&fake), "calls: {:?}", fake.calls());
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
