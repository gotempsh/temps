// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Engine-key resolution for external service backups (ADR-014 Phase 2–4).
//!
//! [`resolve_engine_key`] maps a `external_services` row to the correct engine
//! key string. Handlers call this before enqueuing a `backup_jobs` row so the
//! runner knows which `BackupEngine` to dispatch.
//!
//! ## Routing rules
//!
//! | `service_type` | `topology`   | WAL-G available? | engine key          |
//! |----------------|--------------|------------------|---------------------|
//! | `"postgres"`   | `"cluster"`  | (always WAL-G)   | `"postgres_cluster"` |
//! | `"postgres"`   | standalone, on a worker | yes (asked of its agent) | `"postgres_walg"` |
//! | `"postgres"`   | standalone, on a worker | no      | `"postgres_workload_job"` |
//! | `"postgres"`   | other        | yes              | `"postgres_walg"`   |
//! | `"postgres"`   | other        | no               | `"postgres_pgdump"` |
//! | `"mariadb"` / storage | standalone, on a worker | – | `"worker_agent"` |
//! | `"redis"`      | any, here or on a worker | checked by the engine in the container | `"redis"` |
//! | `"mongodb"`    | any, here or on a worker | checked by the engine in the container | `"mongodb"` |
//! | `"mariadb"`    | any          | yes (PITR tools) | `"mariadb_physical"` |
//! | `"mariadb"`    | any          | no               | `"mariadb_dump"`    |
//! | `"s3"` / `"minio"` / `"blob"` | any | –       | `"s3_mirror"`       |
//! | anything else  | –            | –                | `Err(Unsupported)`  |
//!
//! Every service on a worker node is backed up on that node. A PostgreSQL
//! service on a WAL-G image takes the same engine as on the control plane,
//! whose container steps its node's agent runs (ADR-099); without WAL-G it
//! takes a dump job (`workload_job`). A MongoDB and a Redis take the same
//! `mongodb` and `redis` engines everywhere: the engine checks for WAL-G in
//! the container (through the node's agent for a worker) and runs its
//! container steps on the node that has it. The others are backed up by the
//! node's agent (`worker_agent`).
//!
//! The WAL-G and PITR-tool probes inspect a container on this host's Docker,
//! or, for a worker's PostgreSQL, ask its node's agent.
//! [`resolve_engine_key_on_this_host`] opens the local daemon only for a
//! local probe, so a server without one (`--profile control-plane`) still
//! resolves every worker service. [`resolve_engine_key_for_request`] is what a
//! manual run and its preflight call: it also asks the worker of a Redis or a
//! MongoDB, so a refusal answers the request.

use async_trait::async_trait;
use std::time::Duration;
use temps_core::retry::RetryConfig;
use temps_providers::remote_service_client::BackupTools;
use temps_providers::{ExternalServiceError, ExternalServiceManager, MARIADB_PITR_TOOLS_PROBE};
use thiserror::Error;

/// Asks a worker node whether a tool exists in one of its containers.
///
/// `Ok(false)` only when the check ran and found the tool missing. `Err` when
/// there is no answer: the node turned the check down (its host policy denies
/// it, its agent is too old to have it), was busy, or could not be reached.
/// The caller must then not pick the lesser backup a missing tool would mean.
#[async_trait]
pub trait WorkerToolProbe: Send + Sync {
    /// Whether `wal-g` runs in `container_name` on worker `node_id`: the
    /// check [`container_has_walg`] runs on this host.
    async fn worker_has_walg(
        &self,
        node_id: i32,
        container_name: &str,
    ) -> Result<bool, ExternalServiceError>;

    /// Whether every MariaDB physical-backup and PITR tool resolves in
    /// `container_name` on worker `node_id`: the check
    /// [`container_has_mariadb_pitr_tools`] runs on this host, the same
    /// [`MARIADB_PITR_TOOLS_PROBE`].
    async fn worker_has_mariadb_pitr_tools(
        &self,
        node_id: i32,
        container_name: &str,
    ) -> Result<bool, ExternalServiceError>;
}

/// How long the agent's tool check may take, as the local one.
const WORKER_TOOL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// A check that got no answer is asked again: a dropped connection or a full
/// exec slot passes, and the run fails without an answer. Three tries, so an
/// agent that never answers holds a caller for 18 s at most.
fn worker_probe_retry() -> RetryConfig {
    RetryConfig::new(3)
}

#[async_trait]
impl WorkerToolProbe for ExternalServiceManager {
    async fn worker_has_mariadb_pitr_tools(
        &self,
        node_id: i32,
        container_name: &str,
    ) -> Result<bool, ExternalServiceError> {
        worker_probe_answer(node_id, &worker_probe_retry(), || {
            self.worker_has_backup_tools(node_id, container_name, BackupTools::MariadbPitr)
        })
        .await
    }

    async fn worker_has_walg(
        &self,
        node_id: i32,
        container_name: &str,
    ) -> Result<bool, ExternalServiceError> {
        worker_probe_answer(node_id, &worker_probe_retry(), || {
            self.worker_has_backup_tools(node_id, container_name, BackupTools::WalG)
        })
        .await
    }
}

/// A run that stops because its worker gave no answer to the tool check: a
/// lesser backup is not taken in its place. The executor tries again unless
/// the worker refused or rejected the check, which no retry changes.
pub(super) fn tool_check_failed(
    service: &temps_entities::external_services::Model,
    error: &ExternalServiceError,
) -> crate::execution::BackupError {
    let reason = format!(
        "Could not check the backup tools of {} service {} ('{}') on its worker node, so no \
         backup was taken: {}",
        service.service_type,
        service.id,
        service.name,
        recorded_reason(service.id, error)
    );
    if error.answered_without_running() {
        crate::execution::BackupError::PermanentFailure { reason }
    } else {
        crate::execution::BackupError::Failed { reason }
    }
}

/// What a failed backup records of a tool check without an answer: a refusal
/// as it is, why the agent rejected the request, and of anything else only that
/// there was no answer. The error's own message can name the agent's address,
/// and the reason is also sent in notifications, so that goes to the server log.
fn recorded_reason(service_id: i32, error: &ExternalServiceError) -> String {
    if error.refused_service_operation() {
        return error.to_string();
    }
    tracing::warn!(service_id, %error, "A worker gave no answer to the backup tool check");
    rejected_check(error).unwrap_or_else(|| {
        "the node gave no answer. Check that the node and the service are running; the server log \
         has the details"
            .to_string()
    })
}

/// Why a worker's agent rejected the tool check, and what to look at: asking
/// again gets the same answer. `None` for any other error. The agent's own
/// words are left out: they can name its address.
pub(crate) fn rejected_check(error: &ExternalServiceError) -> Option<String> {
    let ExternalServiceError::ServiceOperationRejected { node, status, .. } = error else {
        return None;
    };
    Some(match status {
        401 => format!(
            "the agent of node '{node}' did not accept this server's token (HTTP 401). A retry \
             gets the same answer: check that the node is still joined to this server"
        ),
        404 => format!(
            "node '{node}' has no container of the service (HTTP 404). A retry gets the same \
             answer: check that the service still runs there"
        ),
        status => format!(
            "the agent of node '{node}' rejected the check (HTTP {status}). A retry gets the same \
             answer; the server log has the details"
        ),
    })
}

/// Ask a worker for its tool check, again after a failure that can pass: see
/// [`WorkerToolProbe`].
async fn worker_probe_answer<Probe, Answer>(
    node_id: i32,
    retry: &RetryConfig,
    probe: Probe,
) -> Result<bool, ExternalServiceError>
where
    Probe: Fn() -> Answer,
    Answer: std::future::Future<Output = Result<bool, ExternalServiceError>>,
{
    retry
        .retry_if(
            || async {
                tokio::time::timeout(WORKER_TOOL_PROBE_TIMEOUT, probe())
                    .await
                    .unwrap_or_else(|_| {
                        Err(ExternalServiceError::AgentUnanswered {
                            node: node_id.to_string(),
                            route: "the backup tool check".to_string(),
                            detail: format!(
                                "no answer within {}s",
                                WORKER_TOOL_PROBE_TIMEOUT.as_secs()
                            ),
                        })
                    })
            },
            // Neither a refusal, a request the agent rejects nor a node that
            // stopped sending heartbeats changes within seconds.
            |error| {
                !error.answered_without_running()
                    && !matches!(error, ExternalServiceError::ServiceNodeLost { .. })
            },
        )
        .await
}

impl ResolveEngineError {
    /// The reason a scheduled backup is recorded as failed with: see
    /// [`recorded_reason`]. Every other variant is its own message.
    pub(crate) fn recorded_reason(&self) -> String {
        match self {
            Self::WorkerCheckFailed {
                service_id,
                service_type,
                node_id,
                source,
                ..
            } => format!(
                "Could not check the backup tools of {service_type} service {service_id} on \
                 worker node {node_id}, so no backup was taken: {}",
                recorded_reason(*service_id, source)
            ),
            other => other.to_string(),
        }
    }
}

/// Error returned by [`resolve_engine_key`] when no engine can be selected.
#[derive(Error, Debug)]
pub enum ResolveEngineError {
    /// The service's `service_type` is not supported by any registered engine.
    #[error(
        "Service type '{service_type}' (service_id={service_id}) is not supported by any backup engine. \
         Supported types: postgres, redis, mongodb, mariadb, s3, minio, blob"
    )]
    Unsupported {
        service_id: i32,
        service_type: String,
    },

    /// Docker probe failed (non-fatal: fall back to pg_dump).
    #[error(
        "WAL-G probe for service_id={service_id} failed (will use pg_dump fallback): {reason}"
    )]
    WalgProbeFailed { service_id: i32, reason: String },

    /// Choosing the engine needs a look inside the service's local container,
    /// and this server cannot reach a Docker daemon.
    #[error(
        "Choosing the backup engine of {service_type} service {service_id} needs this server's \
         Docker daemon to inspect its container, and it cannot be reached: {reason}"
    )]
    LocalDockerUnavailable {
        service_id: i32,
        service_type: String,
        reason: String,
    },

    /// The worker the service runs on gave no answer to the check for backup
    /// tools in its container: it refused, was busy or could not be reached.
    /// Falling back to a logical dump would end WAL
    /// archiving and point-in-time recovery without anyone being told.
    #[error(
        "Choosing the backup engine of {service_type} service {service_id} needs a check in its \
         container on worker node {node_id}, which gave no answer: {source}"
    )]
    WorkerCheckFailed {
        service_id: i32,
        service_type: String,
        node_id: i32,
        /// The engine the check decides for or against, which a scheduled
        /// backup that cannot run is recorded under.
        engine: &'static str,
        #[source]
        source: Box<ExternalServiceError>,
    },
}

/// Whether the engine choice for `service` inspects a local container, or is
/// known from the row alone.
enum EngineChoice {
    Known(&'static str),
    ProbePostgres,
    /// A standalone PostgreSQL on worker `node_id`: its agent is asked.
    ProbeWorkerPostgres {
        node_id: i32,
    },
    ProbeMariadb,
    /// A standalone MariaDB on worker `node_id`: its agent is asked.
    ProbeWorkerMariadb {
        node_id: i32,
    },
}

fn engine_choice(
    service: &temps_entities::external_services::Model,
) -> Result<EngineChoice, ResolveEngineError> {
    match service.service_type.as_str() {
        "postgres" | "postgresql" | "timescale" | "timescaledb" => {
            if service.topology.as_str() == "cluster" {
                return Ok(EngineChoice::Known("postgres_cluster"));
            }
            // A standalone database on a worker node is backed up on that
            // node. Its container is not on this host's Docker, so the
            // WAL-G check asks the node's agent.
            if super::workload_job::takes_job_path(service) {
                if let Some(node_id) = super::workload_job::worker_node(service) {
                    return Ok(EngineChoice::ProbeWorkerPostgres { node_id });
                }
            }
            Ok(EngineChoice::ProbePostgres)
        }
        // A standalone MariaDB on a worker takes the control plane's own
        // engines, run by its node's agent (ADR-099): the PITR-tools check
        // asks the agent.
        "mariadb" if service.topology.as_str() != "cluster" => {
            match super::workload_job::worker_node(service) {
                Some(node_id) => Ok(EngineChoice::ProbeWorkerMariadb { node_id }),
                None => Ok(EngineChoice::ProbeMariadb),
            }
        }
        // Every other service on a worker node is backed up by its node's
        // agent, with the engine's own tool on that node.
        _ if super::worker_agent::takes_agent_path(service) => {
            Ok(EngineChoice::Known(super::worker_agent::ENGINE_KEY))
        }
        "redis" => Ok(EngineChoice::Known("redis")),
        "mongodb" | "mongo" => Ok(EngineChoice::Known("mongodb")),
        "mariadb" => Ok(EngineChoice::ProbeMariadb),
        "rustfs" | "s3" | "minio" | "blob" => Ok(EngineChoice::Known("s3_mirror")),
        other => Err(ResolveEngineError::Unsupported {
            service_id: service.id,
            service_type: other.to_string(),
        }),
    }
}

/// [`resolve_engine_key`], opening this host's Docker daemon only when the
/// choice inspects a local container. What the handlers and the scheduler
/// call: a server without Docker resolves everything else, and says why
/// when it cannot.
pub async fn resolve_engine_key_on_this_host(
    service: &temps_entities::external_services::Model,
    workers: &dyn WorkerToolProbe,
) -> Result<&'static str, ResolveEngineError> {
    match engine_choice(service)? {
        EngineChoice::Known(key) => return Ok(key),
        EngineChoice::ProbeWorkerPostgres { node_id } => {
            return worker_postgres_engine(service, node_id, workers).await
        }
        EngineChoice::ProbeWorkerMariadb { node_id } => {
            return worker_mariadb_engine(service, node_id, workers).await
        }
        EngineChoice::ProbePostgres | EngineChoice::ProbeMariadb => {}
    }
    let docker = bollard::Docker::connect_with_local_defaults().map_err(|error| {
        ResolveEngineError::LocalDockerUnavailable {
            service_id: service.id,
            service_type: service.service_type.clone(),
            reason: error.to_string(),
        }
    })?;
    resolve_engine_key(service, &docker, workers).await
}

/// [`resolve_engine_key_on_this_host`] for a backup someone asks for now. The
/// Redis and MongoDB engines check their worker for WAL-G once they run, so a
/// worker that turns the check down would fail a backup already accepted. It is
/// asked here first, and what it says is the answer to the request. The engine
/// still checks for itself: the worker can change in between.
pub async fn resolve_engine_key_for_request(
    service: &temps_entities::external_services::Model,
    workers: &dyn WorkerToolProbe,
) -> Result<&'static str, ResolveEngineError> {
    let engine = resolve_engine_key_on_this_host(service, workers).await?;
    if matches!(engine, "redis" | "mongodb") {
        if let Some(node_id) = super::workload_job::worker_node(service) {
            workers
                .worker_has_walg(node_id, &service_container_name(service))
                .await
                .map_err(|source| ResolveEngineError::WorkerCheckFailed {
                    service_id: service.id,
                    service_type: service.service_type.clone(),
                    node_id,
                    engine,
                    source: Box::new(source),
                })?;
        }
    }
    Ok(engine)
}

/// The engine of a standalone PostgreSQL on a worker: WAL-G as on the
/// control plane when its image has it, else the node's dump job.
async fn worker_postgres_engine(
    service: &temps_entities::external_services::Model,
    node_id: i32,
    workers: &dyn WorkerToolProbe,
) -> Result<&'static str, ResolveEngineError> {
    let installed = workers
        .worker_has_walg(node_id, &service_container_name(service))
        .await
        .map_err(|source| ResolveEngineError::WorkerCheckFailed {
            service_id: service.id,
            service_type: service.service_type.clone(),
            node_id,
            engine: super::postgres_walg::ENGINE_KEY,
            source: Box::new(source),
        })?;
    Ok(if installed {
        super::postgres_walg::ENGINE_KEY
    } else {
        super::workload_job::ENGINE_KEY
    })
}

/// The engine of a standalone MariaDB on a worker: the one the control
/// plane picks for the same image, from the same check run by the agent.
async fn worker_mariadb_engine(
    service: &temps_entities::external_services::Model,
    node_id: i32,
    workers: &dyn WorkerToolProbe,
) -> Result<&'static str, ResolveEngineError> {
    let installed = workers
        .worker_has_mariadb_pitr_tools(node_id, &service_container_name(service))
        .await
        .map_err(|source| ResolveEngineError::WorkerCheckFailed {
            service_id: service.id,
            service_type: service.service_type.clone(),
            node_id,
            engine: super::mariadb_physical::ENGINE_KEY,
            source: Box::new(source),
        })?;
    Ok(if installed {
        super::mariadb_physical::ENGINE_KEY
    } else {
        super::mariadb_dump::ENGINE_KEY
    })
}

/// Resolve the engine key for a given external service.
///
/// The function is `async` because the Postgres routing requires a Docker probe
/// to check whether WAL-G is installed in the running container. All other
/// service types resolve synchronously (the `async` wrapper has no overhead
/// since the futures are immediately resolved).
///
/// Returns a `'static str` that matches a registered `BackupEngine::engine()`.
pub async fn resolve_engine_key(
    service: &temps_entities::external_services::Model,
    docker: &bollard::Docker,
    workers: &dyn WorkerToolProbe,
) -> Result<&'static str, ResolveEngineError> {
    match engine_choice(service)? {
        EngineChoice::Known(key) => Ok(key),
        EngineChoice::ProbeWorkerPostgres { node_id } => {
            worker_postgres_engine(service, node_id, workers).await
        }
        EngineChoice::ProbeWorkerMariadb { node_id } => {
            worker_mariadb_engine(service, node_id, workers).await
        }
        // Probe for WAL-G in the running container. Container naming must
        // match the legacy provider's `get_container_name()` —
        // `postgres-{name}` for standalone Postgres. Using a different
        // prefix here makes the probe miss every container and silently fall
        // back to pg_dump.
        EngineChoice::ProbePostgres => {
            let container_name = service_container_name(service);
            if container_has_walg(docker, &container_name).await {
                Ok("postgres_walg")
            } else {
                Ok("postgres_pgdump")
            }
        }
        // Cloud-grade PITR needs WAL-G, mariadb-backup (physical base), and
        // mariadb-binlog (binary-log replay) inside the container. Container
        // naming must match the provider's `get_container_name()` —
        // `mariadb-{name}`. Using a different prefix here makes the probe
        // miss every container and silently fall back to the logical dump.
        EngineChoice::ProbeMariadb => {
            let container_name = service_container_name(service);
            if container_has_mariadb_pitr_tools(docker, &container_name).await {
                Ok("mariadb_physical")
            } else {
                Ok("mariadb_dump")
            }
        }
    }
}

/// Resolve the actual container targeted by backup execution and capability
/// probes. Imported services persist their original Docker container name;
/// synthesizing a Temps-managed name for them probes and backs up the wrong
/// container.
pub(crate) fn service_container_name(service: &temps_entities::external_services::Model) -> String {
    service.container_name.clone().unwrap_or_else(|| {
        let prefix = match service.service_type.as_str() {
            "mongodb" | "mongo" => "temps-mongodb",
            "postgres" | "postgresql" | "timescale" | "timescaledb" => "postgres",
            "mariadb" => "mariadb",
            "redis" => "redis",
            _ => service.service_type.as_str(),
        };
        format!("{prefix}-{}", service.name)
    })
}

/// Probe whether `wal-g` is available in `container_name`.
///
/// Uses `which wal-g` via docker exec (detach=true). Returns `false` on any
/// error (container not running, exec failure, etc.) so the caller can fall
/// back to pg_dump gracefully.
///
/// Mirrors the implementation in `temps-providers/src/externalsvc/postgres.rs:536`
/// but is a standalone free function so `temps-backup` does not need to depend
/// on the full `ExternalService` trait.
pub(crate) async fn container_has_walg(docker: &bollard::Docker, container_name: &str) -> bool {
    use bollard::exec::{CreateExecOptions, StartExecOptions};

    let exec = match docker
        .create_exec(
            container_name,
            CreateExecOptions {
                cmd: Some(vec!["which", "wal-g"]),
                attach_stdout: Some(false),
                attach_stderr: Some(false),
                ..Default::default()
            },
        )
        .await
    {
        Ok(e) => e,
        Err(_) => return false,
    };

    match docker
        .start_exec(
            &exec.id,
            Some(StartExecOptions {
                detach: true,
                ..Default::default()
            }),
        )
        .await
    {
        Ok(_) => {}
        Err(_) => return false,
    }

    // Poll the exec for up to 5 seconds to check the exit code.
    for _ in 0..5u32 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        match docker.inspect_exec(&exec.id).await {
            Ok(info) if info.running == Some(false) => {
                return info.exit_code == Some(0);
            }
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Probe whether the MariaDB PITR tools (`wal-g`, `mariadb-backup` and `mariadb-binlog`)
/// are available in `container_name`.
///
/// Both are required: `mariadb-backup` for the physical base and
/// `mariadb-binlog`/`mysqlbinlog` for replay. Returns `false` on any error or
/// if any tool is missing, so existing stock MariaDB containers keep the
/// logical `mariadb_dump` fallback while new managed images use WAL-G.
pub(crate) async fn container_has_mariadb_pitr_tools(
    docker: &bollard::Docker,
    container_name: &str,
) -> bool {
    use bollard::exec::{CreateExecOptions, StartExecOptions};

    // Single shell test: exit 0 only if ALL tools resolve. `mariadb-binlog`
    // and `mysqlbinlog` are the same tool (symlink); accept either.
    let probe = MARIADB_PITR_TOOLS_PROBE;

    let exec = match docker
        .create_exec(
            container_name,
            CreateExecOptions {
                cmd: Some(vec!["sh", "-c", probe]),
                attach_stdout: Some(false),
                attach_stderr: Some(false),
                ..Default::default()
            },
        )
        .await
    {
        Ok(e) => e,
        Err(_) => return false,
    };

    if docker
        .start_exec(
            &exec.id,
            Some(StartExecOptions {
                detach: true,
                ..Default::default()
            }),
        )
        .await
        .is_err()
    {
        return false;
    }

    for _ in 0..5u32 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        match docker.inspect_exec(&exec.id).await {
            Ok(info) if info.running == Some(false) => {
                return info.exit_code == Some(0);
            }
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
    false
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fleet whose agents find no WAL-G, or cannot be asked.
    struct NoWorkers;

    #[async_trait]
    impl WorkerToolProbe for NoWorkers {
        async fn worker_has_walg(
            &self,
            _node_id: i32,
            _container: &str,
        ) -> Result<bool, ExternalServiceError> {
            Ok(false)
        }
        async fn worker_has_mariadb_pitr_tools(
            &self,
            _node_id: i32,
            _container: &str,
        ) -> Result<bool, ExternalServiceError> {
            Ok(false)
        }
    }

    /// A fleet whose agents predate the tool check.
    struct OutdatedWorkers;

    #[async_trait]
    impl WorkerToolProbe for OutdatedWorkers {
        async fn worker_has_walg(
            &self,
            _node_id: i32,
            _container: &str,
        ) -> Result<bool, ExternalServiceError> {
            Err(ExternalServiceError::ServiceOperationUnsupported {
                node: "worker-3".to_string(),
                operation: "check_backup_tools",
            })
        }
        async fn worker_has_mariadb_pitr_tools(
            &self,
            node_id: i32,
            container: &str,
        ) -> Result<bool, ExternalServiceError> {
            self.worker_has_walg(node_id, container).await
        }
    }

    /// A worker that turned the check down gives no answer, and no answer is
    /// not "WAL-G is missing": the caller hears why instead of getting a
    /// logical dump that silently ends point-in-time recovery.
    #[tokio::test]
    async fn a_refused_tool_check_never_picks_the_logical_dump() {
        for (service_type, engine) in [
            ("postgres", super::super::postgres_walg::ENGINE_KEY),
            ("mariadb", super::super::mariadb_physical::ENGINE_KEY),
        ] {
            let mut service = make_service(service_type, "standalone");
            service.node_id = Some(3);
            let error = resolve_engine_key_on_this_host(&service, &OutdatedWorkers)
                .await
                .expect_err("the check was refused");
            assert!(
                matches!(
                    &error,
                    ResolveEngineError::WorkerCheckFailed { node_id: 3, engine: recorded, .. }
                        if *recorded == engine
                ),
                "{error:?}"
            );
            assert!(
                error.to_string().contains("Update the node's agent"),
                "{error}"
            );
        }
    }

    /// A Redis or MongoDB on a worker asks it for its tools once the backup runs.
    /// Someone asking for the backup now hears the worker's refusal instead of
    /// an accepted backup that then fails; a schedule keeps the engine's own check.
    #[tokio::test]
    async fn a_requested_redis_or_mongodb_backup_asks_its_worker_first() {
        for (service_type, container) in [
            ("redis", "redis-test-svc"),
            ("mongodb", "temps-mongodb-test-svc"),
        ] {
            let mut service = make_service(service_type, "standalone");
            // On this server nobody is asked.
            assert_eq!(
                resolve_engine_key_for_request(&service, &OutdatedWorkers)
                    .await
                    .ok(),
                Some(service_type)
            );

            service.node_id = Some(3);
            let error = resolve_engine_key_for_request(&service, &OutdatedWorkers)
                .await
                .expect_err("the worker turned the check down");
            assert!(
                matches!(
                    &error,
                    ResolveEngineError::WorkerCheckFailed { node_id: 3, engine, .. }
                        if *engine == service_type
                ),
                "{error:?}"
            );
            assert_eq!(
                resolve_engine_key_on_this_host(&service, &OutdatedWorkers)
                    .await
                    .ok(),
                Some(service_type)
            );

            // Either answer will do: the engine picks its kind of backup from it.
            let workers = WalgWorkers::default();
            assert_eq!(
                resolve_engine_key_for_request(&service, &workers)
                    .await
                    .ok(),
                Some(service_type)
            );
            assert_eq!(
                *workers.0.lock().expect("asked"),
                vec![(3, container.to_string())]
            );
            assert_eq!(
                resolve_engine_key_for_request(&service, &NoWorkers)
                    .await
                    .ok(),
                Some(service_type)
            );
        }
    }

    /// A rejected request says what to look at, and none of it is the agent's
    /// own text. An agent that never answered has rejected nothing.
    #[test]
    fn a_rejected_check_is_not_reported_as_no_answer() {
        for (status, says) in [
            (401, "did not accept this server's token"),
            (404, "has no container of the service"),
            (400, "rejected the check (HTTP 400)"),
        ] {
            let error = ExternalServiceError::ServiceOperationRejected {
                node: "worker-3".to_string(),
                operation: "check_backup_tools",
                status,
                detail: "http://10.0.0.9:3100: refused".to_string(),
            };
            let reason = recorded_reason(7, &error);
            assert!(reason.contains(says), "{reason}");
            assert!(reason.contains("'worker-3'"), "{reason}");
            assert!(!reason.contains("gave no answer"), "{reason}");
            assert!(!reason.contains("10.0.0.9"), "{reason}");
        }
        assert_eq!(rejected_check(&unreachable()), None);
        assert!(recorded_reason(7, &unreachable()).contains("gave no answer"));
    }

    fn quick_retry() -> RetryConfig {
        RetryConfig::new(3).with_base_delay(Duration::from_millis(1))
    }

    fn unreachable() -> ExternalServiceError {
        ExternalServiceError::InternalError {
            reason: "http://10.0.0.9:3100: connection refused".to_string(),
        }
    }

    /// A check with no answer is asked again, and what the node then says is
    /// the answer, a missing tool included.
    #[tokio::test]
    async fn a_worker_check_that_fails_once_is_asked_again() {
        for installed in [true, false] {
            let calls = AtomicU32::new(0);
            let answer = worker_probe_answer(3, &quick_retry(), || async {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(unreachable())
                } else {
                    Ok(installed)
                }
            })
            .await;
            assert_eq!(answer.expect("answered the second time"), installed);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }

    /// An agent that is down, busy or slow never said the tool is missing, so
    /// the answer is the failure and not `false`, which would mean a dump.
    #[tokio::test(start_paused = true)]
    async fn a_worker_that_never_answers_is_not_a_missing_tool() {
        let calls = AtomicU32::new(0);
        let down = worker_probe_answer(3, &quick_retry(), || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(unreachable())
        })
        .await;
        assert!(
            matches!(&down, Err(ExternalServiceError::InternalError { .. })),
            "{down:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let slow = worker_probe_answer(3, &quick_retry(), std::future::pending).await;
        assert!(
            matches!(&slow, Err(ExternalServiceError::AgentUnanswered { node, .. }) if node == "3"),
            "{slow:?}"
        );
    }

    /// Neither a refusal nor a rejected request changes within seconds, so
    /// each is asked for once.
    #[tokio::test]
    async fn a_refused_worker_check_is_not_asked_again() {
        for refusal in [host_policy_denied, rejected] {
            let calls = AtomicU32::new(0);
            let refused = worker_probe_answer(3, &quick_retry(), || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(refusal())
            })
            .await
            .expect_err("no answer");
            assert_eq!(refused.to_string(), refusal().to_string());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    fn rejected() -> ExternalServiceError {
        ExternalServiceError::ServiceOperationRejected {
            node: "worker-3".to_string(),
            operation: "check_backup_tools",
            status: 404,
            detail: "http://10.0.0.9:3100: no such container".to_string(),
        }
    }

    fn host_policy_denied() -> ExternalServiceError {
        ExternalServiceError::HostPolicyDenied {
            source: temps_host_policy::HostPolicyDenied {
                capability: temps_host_policy::HostCapability::ContainerExec,
                node: "worker-3".to_string(),
            },
        }
    }

    /// Redis and MongoDB ask while the backup runs: the executor retries a
    /// check that found nobody, and stops at a refusal. Neither is a dump.
    #[test]
    fn a_run_without_a_tool_check_answer_fails_and_retries_only_what_can_pass() {
        let service = make_service("redis", "standalone");
        for (error, permanent, named) in [
            (unreachable(), false, false),
            (host_policy_denied(), true, true),
            (rejected(), true, true),
        ] {
            let failed = tool_check_failed(&service, &error);
            assert_eq!(failed.is_permanent(), permanent, "{failed}");
            let failed = failed.to_string();
            assert!(failed.contains("no backup was taken"), "{failed}");
            assert_eq!(failed.contains("worker-3"), named, "{failed}");
            assert!(!failed.contains("10.0.0.9"), "{failed}");
        }
    }

    /// A fleet whose agents find WAL-G, recording what they were asked.
    #[derive(Default)]
    struct WalgWorkers(std::sync::Mutex<Vec<(i32, String)>>);

    #[async_trait]
    impl WorkerToolProbe for WalgWorkers {
        async fn worker_has_walg(
            &self,
            node_id: i32,
            container_name: &str,
        ) -> Result<bool, ExternalServiceError> {
            self.0
                .lock()
                .expect("asked")
                .push((node_id, container_name.to_string()));
            Ok(true)
        }
        async fn worker_has_mariadb_pitr_tools(
            &self,
            node_id: i32,
            container_name: &str,
        ) -> Result<bool, ExternalServiceError> {
            self.worker_has_walg(node_id, container_name).await
        }
    }

    /// Parity (ADR-099): a MariaDB on a worker takes the engine the control
    /// plane takes for the same image, decided by the same PITR-tools check
    /// run by its node's agent; no local Docker is opened.
    #[tokio::test]
    async fn a_worker_mariadb_takes_the_control_plane_engines() {
        let mut service = make_service("mariadb", "standalone");
        service.node_id = Some(3);
        let workers = WalgWorkers::default();
        assert_eq!(
            resolve_engine_key_on_this_host(&service, &workers)
                .await
                .ok(),
            Some(super::super::mariadb_physical::ENGINE_KEY)
        );
        assert_eq!(
            *workers.0.lock().expect("asked"),
            vec![(3, "mariadb-test-svc".to_string())]
        );
        assert_eq!(
            resolve_engine_key_on_this_host(&service, &NoWorkers)
                .await
                .ok(),
            Some(super::super::mariadb_dump::ENGINE_KEY)
        );
    }

    /// Parity (ADR-099): a PostgreSQL on a WAL-G image takes the same engine
    /// on a worker as on the control plane, decided by the same check run by
    /// its node's agent in the service's container; without WAL-G, the
    /// worker's dump job. No local Docker is opened either way.
    #[tokio::test]
    async fn a_worker_postgres_with_walg_takes_the_control_plane_engine() {
        let mut service = make_service("postgres", "standalone");
        service.node_id = Some(3);
        let workers = WalgWorkers::default();
        assert_eq!(
            resolve_engine_key_on_this_host(&service, &workers)
                .await
                .ok(),
            Some(super::super::postgres_walg::ENGINE_KEY)
        );
        assert_eq!(
            *workers.0.lock().expect("asked"),
            vec![(3, "postgres-test-svc".to_string())]
        );
        assert_eq!(
            resolve_engine_key_on_this_host(&service, &NoWorkers)
                .await
                .ok(),
            Some(super::super::workload_job::ENGINE_KEY)
        );
        // A cluster member is never asked: clusters keep their engine.
        let mut cluster = make_service("postgres", "cluster");
        cluster.node_id = Some(3);
        let workers = WalgWorkers::default();
        assert_eq!(
            resolve_engine_key_on_this_host(&cluster, &workers)
                .await
                .ok(),
            Some("postgres_cluster")
        );
        assert!(workers.0.lock().expect("asked").is_empty());
    }

    pub(crate) fn make_service(
        service_type: &str,
        topology: &str,
    ) -> temps_entities::external_services::Model {
        temps_entities::external_services::Model {
            id: 42,
            name: "test-svc".to_string(),
            service_type: service_type.to_string(),
            topology: topology.to_string(),
            status: "running".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            node_id: None,
            version: None,
            slug: None,
            config: None,
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: None,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            workload_mode: Default::default(),
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
            requested_members: None,
        }
    }

    #[test]
    fn a_postgres_on_a_worker_in_enforce_is_backed_up_as_a_job() {
        use temps_entities::external_service_workload_mode::ServiceWorkloadMode;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                // Connecting is lazy: the job path never probes Docker.
                let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
                    return;
                };
                let mut svc = make_service("postgres", "standalone");
                svc.node_id = Some(3);
                svc.workload_mode = ServiceWorkloadMode::Enforce;
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(
                    matches!(result, Ok("postgres_workload_job")),
                    "got: {:?}",
                    result
                );
                // So is one in the default mode: its container is on the
                // worker, never on this host's Docker.
                svc.workload_mode = ServiceWorkloadMode::Legacy;
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(
                    matches!(result, Ok("postgres_workload_job")),
                    "got: {:?}",
                    result
                );
            });
    }

    /// The live failure: on a `--profile control-plane` server, triggering a
    /// backup of a worker's Postgres failed before anything ran, because
    /// choosing the engine opened this host's Docker socket first. A
    /// choice that inspects no local container needs no daemon.
    #[tokio::test]
    async fn engines_that_inspect_no_local_container_resolve_without_docker() {
        let mut worker_postgres = make_service("postgres", "standalone");
        worker_postgres.node_id = Some(3);
        let mut cluster = make_service("postgres", "cluster");
        cluster.node_id = Some(3);
        assert!(matches!(
            engine_choice(&worker_postgres),
            Ok(EngineChoice::ProbeWorkerPostgres { node_id: 3 })
        ));
        assert_eq!(
            resolve_engine_key_on_this_host(&worker_postgres, &NoWorkers)
                .await
                .ok(),
            Some("postgres_workload_job")
        );
        for (service, expected) in [
            (cluster, "postgres_cluster"),
            (make_service("redis", "standalone"), "redis"),
            (make_service("mongodb", "standalone"), "mongodb"),
            (make_service("s3", "standalone"), "s3_mirror"),
        ] {
            let result = engine_choice(&service);
            assert!(
                matches!(result, Ok(EngineChoice::Known(key)) if key == expected),
                "{} on node {:?}",
                service.service_type,
                service.node_id
            );
            assert_eq!(
                resolve_engine_key_on_this_host(&service, &NoWorkers)
                    .await
                    .ok(),
                Some(expected)
            );
        }

        // A local Postgres or MariaDB still inspects its container.
        assert!(matches!(
            engine_choice(&make_service("postgres", "standalone")),
            Ok(EngineChoice::ProbePostgres)
        ));
        assert!(matches!(
            engine_choice(&make_service("mariadb", "standalone")),
            Ok(EngineChoice::ProbeMariadb)
        ));
    }

    /// Every non-PostgreSQL service on a worker is backed up by its node's
    /// agent, resolved without this host's Docker; MariaDB is no longer
    /// refused. The same types on the control plane keep their engines.
    #[tokio::test]
    async fn worker_services_resolve_to_the_agent_engine_without_docker() {
        for service_type in ["s3", "rustfs", "blob"] {
            let mut service = make_service(service_type, "standalone");
            service.node_id = Some(3);
            assert_eq!(
                resolve_engine_key_on_this_host(&service, &NoWorkers)
                    .await
                    .ok(),
                Some(super::super::worker_agent::ENGINE_KEY),
                "{service_type} on a worker"
            );
        }
        assert!(matches!(
            engine_choice(&make_service("mariadb", "standalone")),
            Ok(EngineChoice::ProbeMariadb)
        ));
        assert!(matches!(
            engine_choice(&make_service("redis", "standalone")),
            Ok(EngineChoice::Known("redis"))
        ));
        // Redis on a worker takes the control plane's own engine, resolved
        // without this host's Docker.
        let mut worker_redis = make_service("redis", "standalone");
        worker_redis.node_id = Some(3);
        assert_eq!(
            resolve_engine_key_on_this_host(&worker_redis, &NoWorkers)
                .await
                .ok(),
            Some("redis")
        );
    }

    /// Parity (ADR-099): a MongoDB takes the same engine on a worker as on
    /// the control plane, without this host's Docker; the engine checks for
    /// WAL-G in the container, on the node that runs it.
    #[tokio::test]
    async fn a_worker_mongodb_takes_the_control_plane_engine() {
        for service_type in ["mongodb", "mongo"] {
            let local = make_service(service_type, "standalone");
            let mut worker = local.clone();
            worker.node_id = Some(3);
            for service in [&local, &worker] {
                assert!(matches!(
                    engine_choice(service),
                    Ok(EngineChoice::Known(key)) if key == super::super::mongodb::ENGINE_KEY
                ));
                assert_eq!(
                    resolve_engine_key_on_this_host(service, &NoWorkers)
                        .await
                        .ok(),
                    Some(super::super::mongodb::ENGINE_KEY),
                    "{service_type} on node {:?}",
                    service.node_id
                );
            }
        }
    }

    #[test]
    fn test_redis_resolves_to_redis() {
        let svc = make_service("redis", "standalone");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let docker = bollard::Docker::connect_with_local_defaults();
                if docker.is_err() {
                    return; // no Docker available in test env, skip
                }
                let docker = docker.unwrap();
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(matches!(result, Ok("redis")), "got: {:?}", result);
            });
    }

    #[test]
    fn test_mongodb_resolves_to_mongodb() {
        let svc = make_service("mongodb", "standalone");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let docker = bollard::Docker::connect_with_local_defaults();
                if docker.is_err() {
                    return;
                }
                let docker = docker.unwrap();
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(matches!(result, Ok("mongodb")), "got: {:?}", result);
            });
    }

    #[test]
    fn test_s3_resolves_to_s3_mirror() {
        let svc = make_service("s3", "standalone");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let docker = bollard::Docker::connect_with_local_defaults();
                if docker.is_err() {
                    return;
                }
                let docker = docker.unwrap();
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(matches!(result, Ok("s3_mirror")), "got: {:?}", result);
            });
    }

    #[test]
    fn test_minio_resolves_to_s3_mirror() {
        let svc = make_service("minio", "standalone");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let docker = bollard::Docker::connect_with_local_defaults();
                if docker.is_err() {
                    return;
                }
                let docker = docker.unwrap();
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(matches!(result, Ok("s3_mirror")), "got: {:?}", result);
            });
    }

    #[test]
    fn test_postgres_cluster_resolves_to_postgres_cluster() {
        let svc = make_service("postgres", "cluster");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let docker = bollard::Docker::connect_with_local_defaults();
                if docker.is_err() {
                    return;
                }
                let docker = docker.unwrap();
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(
                    matches!(result, Ok("postgres_cluster")),
                    "got: {:?}",
                    result
                );
            });
    }

    #[test]
    fn test_mariadb_resolves_to_dump_when_pitr_tools_absent() {
        // With no running `mariadb-test-svc` container, the PITR-tools probe
        // fails and dispatch must fall back to the logical dump engine.
        let svc = make_service("mariadb", "standalone");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let docker = bollard::Docker::connect_with_local_defaults();
                if docker.is_err() {
                    return;
                }
                let docker = docker.unwrap();
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(matches!(result, Ok("mariadb_dump")), "got: {:?}", result);
            });
    }

    #[test]
    fn test_unsupported_service_type() {
        let svc = make_service("elasticsearch", "standalone");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let docker = bollard::Docker::connect_with_local_defaults();
                if docker.is_err() { return; }
                let docker = docker.unwrap();
                let result = resolve_engine_key(&svc, &docker, &NoWorkers).await;
                assert!(matches!(result, Err(ResolveEngineError::Unsupported { service_type, .. }) if service_type == "elasticsearch"));
            });
    }

    #[test]
    fn imported_service_uses_persisted_container_name() {
        let mut service = make_service("postgres", "standalone");
        service.container_name = Some("imported-production-db".to_string());

        assert_eq!(service_container_name(&service), "imported-production-db");
    }

    #[test]
    fn managed_service_uses_engine_specific_container_name() {
        assert_eq!(
            service_container_name(&make_service("mongodb", "standalone")),
            "temps-mongodb-test-svc"
        );
        assert_eq!(
            service_container_name(&make_service("redis", "standalone")),
            "redis-test-svc"
        );
    }
}
