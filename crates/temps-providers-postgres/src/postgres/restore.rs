// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Restoring managed PostgreSQL from WAL-G and pg_dump backups.

use super::*;
use crate::externalsvc::{ExternalService, ServiceConfig};
use bollard::Docker;
use futures::StreamExt;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};
use urlencoding;

/// Where a WAL-G restore records the PID of its `backup-fetch`, so a
/// cancelled restore can stop the fetch without relying on `pkill`.
pub(super) const WALG_FETCH_PID_FILE: &str = "/tmp/walg_fetch.pid";

/// Scratch directory on the data volume a WAL-G restore fetches into.
pub(super) const WALG_RESTORE_TEMP: &str = "/var/lib/postgresql/restore_temp";

/// Applies a staged `pg_dumpall` dump (`/backup.sql`) through the restore
/// filter (`$TEMPS_RESTORE_FILTER`) as `$TEMPS_RESTORE_USER`, from the
/// `postgres` database the dump expects to start in, stopping at the first
/// failed statement. POSIX `sh` has no `pipefail`, so the filter's status is
/// carried out of the pipeline in a file (removed first, so a filter that
/// never wrote one reads as a failure); a failed filter exits 70. Names and
/// the program arrive in the environment, never in the script.
const CLUSTER_DUMP_RESTORE_SCRIPT: &str =
    "rc=$(mktemp /tmp/temps-restore-filter.XXXXXX) || exit 70; \
     { awk \"$TEMPS_RESTORE_FILTER\" /backup.sql; echo $? > \"$rc\"; } \
     | psql -X -v ON_ERROR_STOP=1 --no-password -U \"$TEMPS_RESTORE_USER\" -d postgres; \
     psql_rc=$?; filter_rc=$(cat \"$rc\" 2>/dev/null); rm -f \"$rc\"; \
     if [ \"$filter_rc\" != 0 ]; then echo \"temps: filtering the dump failed: awk exited \
     ${filter_rc:-without a status}\" >&2; exit 70; fi; exit $psql_rc";

/// Whether the staged plain-format dump at `path` is a `pg_dumpall` dump
/// (read from its first lines only).
async fn dump_starts_as_cluster_dump(path: &std::path::Path) -> std::io::Result<bool> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path).await?;
    let mut head = vec![0u8; 512];
    let mut filled = 0;
    while filled < head.len() {
        let read = file.read(&mut head[filled..]).await?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(crate::dump_filter::is_cluster_dump(
        &String::from_utf8_lossy(&head[..filled]),
    ))
}

pub(super) fn postgres_startup_error_is_transient(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::TimedOut
        ),
        sqlx::Error::Database(error) => {
            matches!(error.code().as_deref(), Some("57P01" | "57P02" | "57P03"))
        }
        _ => false,
    }
}

/// Called under the restore's readiness deadline. A running imported container
/// may have no Docker healthcheck and still be starting or replaying WAL.
pub(super) async fn wait_for_restored_postgres<F, Fut>(
    mut probe: F,
    delay: Duration,
) -> Result<(), sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, sqlx::Error>>,
{
    loop {
        match probe().await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) if postgres_startup_error_is_transient(&error) => {}
            Err(error) => return Err(error),
        }
        sleep(delay).await;
    }
}

fn restore_login_guidance(sqlstate: Option<&str>) -> Option<&'static str> {
    match sqlstate {
        Some("28P01" | "28000") => Some(concat!(
            "PostgreSQL rejected the configured login. Check the destination service's username and password. ",
            "A physical restore requires the login stored in the selected backup."
        )),
        Some("3D000") => Some(concat!(
            "PostgreSQL could not find the configured database name. Check the destination service's database name. ",
            "For a physical restore, use a database present in the selected backup."
        )),
        _ => None,
    }
}

impl PostgresService {
    /// Shell script that stops a running WAL-G `backup-fetch` (by the PID it
    /// recorded), escalating to SIGKILL, and only then deletes what a
    /// cancelled restore staged on the volume. Exits 0 once the fetch is
    /// confirmed gone (or none was running) and 3 if it is still alive, in
    /// which case nothing is deleted.
    ///
    /// A recorded PID is only signalled while it still belongs to a
    /// `backup-fetch` process: the file can outlive the fetch (a crash, a
    /// container restart) and its PID be reused by a PostgreSQL backend,
    /// which must never be killed. The identity comes from
    /// `/proc/<pid>/cmdline`, falling back to `ps` where `/proc` is absent.
    fn walg_fetch_abort_script(restore_temp: &str) -> String {
        Self::walg_fetch_abort_script_with(restore_temp, WALG_FETCH_PID_FILE)
    }

    /// The command that runs WAL-G `backup-fetch` into `restore_temp`.
    ///
    /// The fetch runs in the background of its shell so its PID can be
    /// recorded: a cancelled restore stops it by PID (see `stop_walg_fetch`)
    /// instead of depending on pkill being installed. The PID file is removed
    /// as soon as the fetch exits (keeping its exit code), so it never names
    /// a process that is not the fetch.
    fn walg_fetch_command(restore_temp: &str, fetch_target: &str) -> String {
        format!(
            "mkdir -p {restore_temp} && rm -rf {restore_temp}/* && {{ wal-g backup-fetch {restore_temp} {fetch_target} > /tmp/walg_restore.log 2>&1 & echo $! > {WALG_FETCH_PID_FILE}; wait $!; rc=$?; rm -f {WALG_FETCH_PID_FILE}; exit $rc; }}"
        )
    }

    fn walg_fetch_abort_script_with(restore_temp: &str, pid_file: &str) -> String {
        format!(
            "is_fetch() {{ if [ -r /proc/$1/cmdline ]; then tr '\\000' ' ' < /proc/$1/cmdline | grep -q backup-fetch; \
             else ps -p \"$1\" -o args= 2>/dev/null | grep -q backup-fetch; fi; }}; \
             if [ -f {pid_file} ]; then pid=$(cat {pid_file}); \
             if [ -n \"$pid\" ] && is_fetch \"$pid\"; then kill \"$pid\" 2>/dev/null; \
             i=0; while is_fetch \"$pid\" && [ $i -lt 10 ]; do sleep 1; i=$((i+1)); done; \
             if is_fetch \"$pid\"; then kill -9 \"$pid\" 2>/dev/null; \
             i=0; while is_fetch \"$pid\" && [ $i -lt 5 ]; do sleep 1; i=$((i+1)); done; fi; \
             if is_fetch \"$pid\"; then echo \"wal-g backup-fetch (pid $pid) is still running\" >&2; exit 3; fi; fi; fi; \
             rm -rf {restore_temp} /var/lib/postgresql/walg-restore.env {pid_file}",
            pid_file = pid_file,
            restore_temp = restore_temp,
        )
    }

    /// Stop a WAL-G restore download in `container_name` and confirm it has
    /// exited, then remove what it staged. `fetch_exec` is the Docker exec
    /// that started the fetch, when known: it must also report not running.
    ///
    /// `Err` means the fetch may still be writing; callers must not release
    /// the service. A container that does not exist or is not running has no
    /// fetch left, which counts as stopped.
    pub(super) async fn stop_walg_fetch(
        &self,
        container_name: &str,
        restore_temp: &str,
        fetch_exec: Option<&str>,
    ) -> std::result::Result<(), String> {
        use bollard::errors::Error as DockerError;
        use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};

        info!(
            "Stopping WAL-G fetch and removing '{}' in container '{}'",
            restore_temp, container_name
        );
        let gone = |e: &DockerError| {
            matches!(
                e,
                DockerError::DockerResponseServerError {
                    status_code: 404 | 409,
                    ..
                }
            )
        };
        let script = Self::walg_fetch_abort_script(restore_temp);
        let exec = match self
            .docker
            .create_exec(
                container_name,
                CreateExecOptions {
                    cmd: Some(vec!["sh", "-c", script.as_str()]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    user: Some("postgres"),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(exec) => exec,
            // No container, or a stopped one: no process can be running in it.
            Err(e) if gone(&e) => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "could not run the stop script in container '{}': {}",
                    container_name, e
                ))
            }
        };
        match self
            .docker
            .start_exec(&exec.id, None::<StartExecOptions>)
            .await
        {
            Ok(StartExecResults::Attached { mut output, .. }) => {
                // Drain output so the script runs to completion first.
                while output.next().await.is_some() {}
            }
            Ok(StartExecResults::Detached) => {}
            Err(e) if gone(&e) => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "could not run the stop script in container '{}': {}",
                    container_name, e
                ))
            }
        }
        let exit_code = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .map_err(|e| {
                format!(
                    "could not read the stop script's result in container '{}': {}",
                    container_name, e
                )
            })?
            .exit_code;
        if exit_code != Some(0) {
            return Err(format!(
                "the stop script in container '{}' exited with {:?}: the wal-g fetch is still running",
                container_name, exit_code
            ));
        }
        // The process is gone; the exec that launched it must agree.
        if let Some(fetch_exec) = fetch_exec {
            for _ in 0..50 {
                match self.docker.inspect_exec(fetch_exec).await {
                    Ok(inspect) if inspect.running == Some(true) => {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    Ok(_) => return Ok(()),
                    Err(e) if gone(&e) => return Ok(()),
                    Err(e) => {
                        return Err(format!(
                            "could not confirm the wal-g fetch exec in container '{}' stopped: {}",
                            container_name, e
                        ))
                    }
                }
            }
            return Err(format!(
                "the wal-g fetch exec in container '{}' still reports running 10s after it was killed",
                container_name
            ));
        }
        Ok(())
    }

    pub(super) async fn wait_for_restored_database(
        &self,
        config: &PostgresConfig,
    ) -> std::result::Result<(), PostgresArchiveVerificationError> {
        use sqlx::Connection;

        // A server that exits on start (a restored setting naming a file the
        // service does not have) never answers: when the wait ends, the
        // container's own state and logs say why, not a bare timeout.
        let container = self.get_live_container_name(config);
        let restarts_before =
            crate::externalsvc::restore_container_state::restart_count(&self.docker, &container)
                .await;
        let connection = format!(
            "postgres://{}:{}@{}:{}/{}?sslmode={}",
            urlencoding::encode(&config.username),
            urlencoding::encode(&config.password),
            config.host,
            config.port,
            urlencoding::encode(&config.database),
            urlencoding::encode(config.ssl_mode.as_deref().unwrap_or("disable")),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(90),
            wait_for_restored_postgres(
                || async {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        let mut database = sqlx::PgConnection::connect(&connection).await?;
                        let ready = sqlx::query_scalar::<_, bool>("SELECT NOT pg_is_in_recovery()")
                            .fetch_one(&mut database)
                            .await;
                        let _ = database.close().await;
                        ready
                    })
                    .await
                    .map_err(|_| {
                        sqlx::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "restored PostgreSQL readiness probe timed out",
                        ))
                    })?
                },
                Duration::from_millis(500),
            ),
        )
        .await;
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                let reason =
                    match crate::externalsvc::restore_container_state::stopped_container_error(
                        &self.docker,
                        &container,
                        restarts_before,
                    )
                    .await
                    {
                        Some(stopped) => format!(
                            "the restored database did not start within 90 seconds: {stopped}"
                        ),
                        None => "the restored database did not finish starting and recovering \
                             within 90 seconds"
                            .to_string(),
                    };
                return Err(PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason,
                });
            }
        };
        result.map_err(|error| PostgresArchiveVerificationError {
            service_name: self.name.clone(),
            reason: restore_login_guidance(
                error
                    .as_database_error()
                    .and_then(|db| db.code())
                    .as_deref(),
            )
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!("could not verify the restored database's readiness: {error}")
            }),
        })
    }

    async fn restore_backup_file(
        &self,
        docker: &Docker,
        container_name: &str,
        backup_path: &std::path::Path,
        username: &str,
        password: &str,
    ) -> Result<()> {
        // Stream the staged dump into the container: constant memory, and no
        // host path has to be shared with the Docker daemon.
        crate::externalsvc::container_upload::upload_file_to_container(
            docker,
            container_name,
            backup_path,
            "/",
            "backup.sql",
            0o644,
        )
        .await
        .map_err(|e| {
            EngineError::failed(
                &self.name,
                format!(
                    "Failed to upload backup file to container {}: {}",
                    container_name, e
                ),
            )
        })?;

        // Apply it with ON_ERROR_STOP, so a failed statement fails the
        // restore instead of psql exiting 0 with the dump half applied. A
        // `pg_dumpall` dump goes through the filter that lets the statements
        // a live server refuses by design succeed (see `dump_filter`), from
        // the `postgres` database the dump expects to start in.
        let cluster_dump = dump_starts_as_cluster_dump(backup_path)
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!(
                        "Failed to read the staged backup '{}' to restore into container {}: {}",
                        backup_path.display(),
                        container_name,
                        e
                    ),
                )
            })?;
        let password_env = format!("PGPASSWORD={}", password);
        let admin_env = format!("PGUSER={}", username);
        let user_env = format!("TEMPS_RESTORE_USER={}", username);
        let filter_env = format!(
            "TEMPS_RESTORE_FILTER={}",
            crate::dump_filter::PG_DUMPALL_RESTORE_FILTER_AWK
        );
        let mut env = vec![
            password_env.as_str(),
            user_env.as_str(),
            filter_env.as_str(),
        ];
        let guarded_replay;
        let cmd = if cluster_dump {
            env.extend([admin_env.as_str(), "PGHOST=", "PGHOSTADDR="]);
            guarded_replay = super::project_login::ProjectLoginAccess::guarded_cluster_dump_command(
                CLUSTER_DUMP_RESTORE_SCRIPT,
            );
            vec!["sh", "-c", guarded_replay.as_str()]
        } else {
            vec![
                "psql",
                "-X",
                "-v",
                "ON_ERROR_STOP=1",
                "-U",
                username,
                "-f",
                "/backup.sql",
            ]
        };
        let exec = docker
            .create_exec(
                container_name,
                bollard::exec::CreateExecOptions {
                    cmd: Some(cmd),
                    env: Some(env),
                    user: cluster_dump.then_some("postgres"),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                EngineError::failed(&self.name, format!("Failed to create exec: {}", e))
            })?;

        let mut replay_finished = false;
        let replay = async {
            let output = docker.start_exec(&exec.id, None).await?;
            let mut stderr_tail = String::new();
            if let bollard::exec::StartExecResults::Attached { mut output, .. } = output {
                while let Some(Ok(output)) = output.next().await {
                    match output {
                        bollard::container::LogOutput::StdOut { message } => {
                            info!("stdout: {}", String::from_utf8_lossy(&message));
                        }
                        bollard::container::LogOutput::StdErr { message } => {
                            let stderr = String::from_utf8_lossy(&message);
                            error!("stderr: {}", stderr);
                            crate::externalsvc::exec_util::keep_tail(
                                &mut stderr_tail,
                                &stderr,
                                crate::externalsvc::exec_util::RESTORE_ERROR_TAIL,
                            );
                        }
                        _ => {}
                    }
                }
            }
            let inspect = docker.inspect_exec(&exec.id).await?;
            replay_finished = inspect.running != Some(true) && inspect.exit_code.is_some();
            if !replay_finished {
                return Err(EngineError::failed(
                    &self.name,
                    format!("Could not confirm the end of the PostgreSQL dump replay in '{container_name}'"),
                ));
            }
            crate::externalsvc::exec_util::restore_tool_outcome(
                &self.name,
                "psql",
                container_name,
                inspect.exit_code,
                &stderr_tail,
            )
        }.await;
        if cluster_dump && replay_finished {
            let rules = super::project_login::ProjectLoginAccess::restore_database_rules(
                docker,
                container_name,
                username,
                password,
                "postgres",
            )
            .await;
            if let (Err(replay_error), Err(rules_error)) = (&replay, &rules) {
                return Err(EngineError::failed(
                    &self.name,
                    format!("Cluster dump replay failed: {replay_error}. Could not restore project login rules: {rules_error}"),
                ));
            }
            return replay.and(rules);
        }
        replay
    }

    /// Restore a custom-format pg_dump backup via pg_restore inside the container.
    /// Used for backward compatibility with backups created before the switch to plain format.
    async fn restore_custom_backup_file(
        &self,
        docker: &Docker,
        container_name: &str,
        backup_path: &std::path::Path,
        username: &str,
        password: &str,
    ) -> Result<()> {
        crate::externalsvc::container_upload::upload_file_to_container(
            docker,
            container_name,
            backup_path,
            "/",
            "backup.pgdump",
            0o644,
        )
        .await
        .map_err(|e| {
            EngineError::failed(
                &self.name,
                format!(
                    "Failed to upload backup file to container {}: {}",
                    container_name, e
                ),
            )
        })?;

        // Execute pg_restore inside the container
        let password_env = format!("PGPASSWORD={}", password);
        let exec = docker
            .create_exec(
                container_name,
                bollard::exec::CreateExecOptions {
                    cmd: Some(vec![
                        "pg_restore",
                        "--verbose",
                        "--clean",
                        "--if-exists",
                        "--no-password",
                        "-U",
                        username,
                        "-d",
                        username, // default database is same as username
                        "/backup.pgdump",
                    ]),
                    env: Some(vec![password_env.as_str()]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to create pg_restore exec: {}", e),
                )
            })?;

        let output = docker.start_exec(&exec.id, None).await?;
        let mut stderr_tail = String::new();
        if let bollard::exec::StartExecResults::Attached { mut output, .. } = output {
            while let Some(Ok(output)) = output.next().await {
                match output {
                    bollard::container::LogOutput::StdOut { message } => {
                        info!("pg_restore stdout: {}", String::from_utf8_lossy(&message));
                    }
                    bollard::container::LogOutput::StdErr { message } => {
                        // pg_restore emits progress info on stderr, log at debug level
                        let stderr = String::from_utf8_lossy(&message);
                        debug!("pg_restore stderr: {}", stderr);
                        crate::externalsvc::exec_util::keep_tail(
                            &mut stderr_tail,
                            &stderr,
                            crate::externalsvc::exec_util::RESTORE_ERROR_TAIL,
                        );
                    }
                    _ => {}
                }
            }
        }
        // pg_restore exits non-zero when any object failed to restore.
        let inspect = docker.inspect_exec(&exec.id).await?;
        crate::externalsvc::exec_util::restore_tool_outcome(
            &self.name,
            "pg_restore",
            container_name,
            inspect.exit_code,
            &stderr_tail,
        )
    }

    /// The WAL-G restore a worker's agent runs for the control plane: the
    /// same [`Self::restore_from_walg`] as on the control plane, in place.
    /// `gate` is the node's deadline: it stops the fetch while only staged
    /// files exist, and never once the server was stopped for the swap.
    #[allow(
        clippy::too_many_arguments,
        reason = "the restore's inputs, as restore_from_walg"
    )]
    pub async fn restore_walg_in_place(
        &self,
        s3_credentials: &crate::externalsvc::S3Credentials,
        walg_s3_prefix: &str,
        service_config: ServiceConfig,
        live_target_config: &ServiceConfig,
        recovery_target: Option<&crate::externalsvc::RecoveryTarget>,
        target_user_data: Option<&str>,
        restored_login: crate::externalsvc::RestoredLogin,
        gate: &dyn crate::externalsvc::RestoreGate,
    ) -> Result<()> {
        self.restore_from_walg(
            s3_credentials,
            walg_s3_prefix,
            service_config,
            Some(live_target_config),
            recovery_target,
            target_user_data,
            restored_login,
            gate,
        )
        .await
    }

    /// Check, from `container_name`, that WAL-G can open a TCP connection to
    /// the store a restore reads at `endpoint`. Bounded by
    /// [`CONNECT_PROBE_TIMEOUT_SECS`]; an unreachable store fails the restore
    /// before anything is fetched or changed. An image without bash or nc
    /// cannot tell, and the restore goes ahead. Without an endpoint WAL-G
    /// works out AWS's own address for its region and partition, which this
    /// check would only guess (`amazonaws.com.cn` in China), so nothing is
    /// checked.
    ///
    /// [`CONNECT_PROBE_TIMEOUT_SECS`]: crate::externalsvc::tcp_probe::CONNECT_PROBE_TIMEOUT_SECS
    pub(super) async fn require_restore_store_reachable(
        &self,
        container_name: &str,
        endpoint: Option<&str>,
    ) -> Result<()> {
        use crate::externalsvc::tcp_probe::{
            connect_probe_fragment, endpoint_host_port, probe_env, ConnectProbe,
            CONNECT_PROBE_TIMEOUT_SECS,
        };
        let Some(endpoint) = endpoint else {
            debug!(
                service = %self.name,
                container = %container_name,
                "The restore reads AWS S3 at the address WAL-G resolves for its region; not \
                 checking it from the container"
            );
            return Ok(());
        };
        let node_id = self.node.as_ref().map(|node| node.node_id);
        let Some((host, port)) = endpoint_host_port(endpoint) else {
            return Err(EngineError::OperationFailed {
                service: self.name.clone(),
                reason: format!(
                    "the restore cannot check its S3 store from container '{container_name}' on \
                     {}: the endpoint '{endpoint}' cannot be parsed",
                    describe_restore_node(node_id)
                ),
            });
        };
        let output = crate::externalsvc::exec_util::run_exec(
            &self.docker,
            container_name,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                // The exec fails on a non-zero exit, so the probe's status is
                // printed instead.
                format!(
                    "{} echo \"{RESTORE_PROBE_MARKER}$reach\"",
                    connect_probe_fragment(CONNECT_PROBE_TIMEOUT_SECS)
                ),
            ],
            Some(probe_env(&host, port)),
            Duration::from_secs(CONNECT_PROBE_TIMEOUT_SECS + 15),
        )
        .await?;
        let probe = restore_probe_from_output(&output.output, CONNECT_PROBE_TIMEOUT_SECS)
            .ok_or_else(|| EngineError::OperationFailed {
                service: self.name.clone(),
                reason: format!(
                    "the restore's check of its S3 store at {endpoint} from container \
                     '{container_name}' on {} reported no result: {}",
                    describe_restore_node(node_id),
                    output.output.trim()
                ),
            })?;
        if probe == ConnectProbe::Unavailable {
            warn!(
                service = %self.name,
                container = %container_name,
                "{}; starting the restore",
                probe.describe(&host, port)
            );
        }
        match store_unreachable_reason(container_name, node_id, endpoint, &probe, &host, port) {
            Some(reason) => Err(EngineError::OperationFailed {
                service: self.name.clone(),
                reason,
            }),
            None => Ok(()),
        }
    }

    /// Restore from a WAL-G backup stored in S3.
    ///
    /// WAL-G restore requires stopping PostgreSQL, clearing PGDATA, fetching the backup,
    /// and restarting. This is done via `docker exec` commands.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn restore_from_walg(
        &self,
        s3_credentials: &crate::externalsvc::S3Credentials,
        walg_s3_prefix: &str,
        service_config: ServiceConfig,
        live_target_config: Option<&ServiceConfig>,
        recovery_target: Option<&crate::externalsvc::RecoveryTarget>,
        target_user_data: Option<&str>,
        restored_login: crate::externalsvc::RestoredLogin,
        gate: &dyn crate::externalsvc::RestoreGate,
    ) -> Result<()> {
        use bollard::exec::CreateExecOptions;

        let postgres_config = self.get_postgres_config(service_config.clone())?;
        let container_name = self.get_live_container_name(&postgres_config);
        if postgres_config.container_name.is_some() {
            let container = self
                .docker
                .inspect_container(
                    &container_name,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .map_err(|error| PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: format!(
                        "could not verify the imported container's startup policy: {error}"
                    ),
                })?;
            let startup = container
                .config
                .as_ref()
                .map(|config| {
                    config
                        .entrypoint
                        .iter()
                        .flatten()
                        .chain(config.cmd.iter().flatten())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            // The data swap inherits the backup origin's login, but this
            // running imported target still authenticates with its own login.
            let live_config = live_target_config
                .map(|config| self.get_postgres_config(config.clone()))
                .transpose()?
                .unwrap_or_else(|| postgres_config.clone());
            let command_line_archiving = self.imported_archive_mode_source(&live_config).await?;
            if postgres_cmd_pins_archive_mode_on(&startup) || command_line_archiving {
                return Err(PostgresArchiveVerificationError {
                    service_name: self.name.clone(),
                    reason: "the imported container's startup command pins archive_mode on. Change its startup setting to off, or restore into a new managed service before retrying; the original database has not been changed".to_string(),
                }.into());
            }
        }

        // The restore ends by recreating a managed container from the
        // service's specification. Refuse up front, before fetching or
        // touching anything, when that container would not mount the storage
        // the current one uses: the restored data would land where the new
        // container never looks (#1415). A worker's container is rebuilt
        // from its own specification, which mounts what it mounts.
        if postgres_config.container_name.is_none() && self.node.is_none() {
            let replacement = self.replacement_storage(&postgres_config)?;
            crate::externalsvc::recreate_guard::preflight(
                &self.docker,
                crate::externalsvc::recreate_guard::ManagedEngine::Postgres,
                &self.name,
                &container_name,
                &replacement,
                "restoring a backup in place",
            )
            .await?;
        }

        // How the container comes back after the swap, and the volume it
        // mounts, read while it still runs as it did. The swap keeps the
        // original aside until the restored server has promoted, and an
        // original an earlier restore kept is never touched.
        let live_service_config = live_target_config
            .cloned()
            .unwrap_or_else(|| service_config.clone());
        let live_config = self.get_postgres_config(live_service_config.clone())?;
        let (swap_recreate, volume_binds) = self
            .plan_swap_recreate(
                &container_name,
                &service_config,
                &postgres_config,
                &live_config,
                &live_service_config,
            )
            .await?;
        self.ensure_no_kept_original(&container_name).await?;

        info!(
            "Restoring PostgreSQL from WAL-G backup (prefix: {}) in container '{}'",
            walg_s3_prefix, container_name
        );

        let (walg_s3_prefix, snapshot_name) = match walg_snapshot(walg_s3_prefix) {
            Some((root, name)) => (root, Some(name)),
            None => (walg_s3_prefix, None),
        };
        // Build WAL-G environment variables
        let mut walg_env: Vec<String> = vec![
            format!("WALG_S3_PREFIX={}", walg_s3_prefix),
            format!("AWS_ACCESS_KEY_ID={}", s3_credentials.access_key_id),
            format!("AWS_SECRET_ACCESS_KEY={}", s3_credentials.secret_key),
            format!("AWS_REGION={}", s3_credentials.region),
            format!("PGUSER={}", postgres_config.username),
            format!("PGPASSWORD={}", postgres_config.password),
            format!("PGDATABASE={}", postgres_config.database),
            "PGHOST=localhost".to_string(),
            format!("PGPORT={}", POSTGRES_INTERNAL_PORT),
        ];
        // Absent unless this source holds a temporary (STS-style)
        // credential, so a long-lived one produces the exact environment
        // it always did.
        walg_env.extend(s3_credentials.session_token_env());

        // A store on another node is reached over the overlay: the
        // container this restore runs in joins it, as a managed container
        // does, before anything in it reads the store. A no-op when it is
        // already on it (the container a new-service restore created joined
        // when it was created) or when the bridge reaches the store.
        self.join_restore_network(&container_name).await?;

        // Resolve S3 endpoint for use inside the Docker container.
        let resolved_endpoint = s3_credentials
            .resolve_endpoint_for_container(&self.docker, &container_name)
            .await;
        if let Some(resolved_endpoint) = &resolved_endpoint {
            walg_env.push(format!("AWS_ENDPOINT={}", resolved_endpoint));
        }
        // Before fetching anything: WAL-G against a store this container
        // cannot reach retries for a long time, and the restore hung with
        // nothing to say why.
        self.require_restore_store_reachable(&container_name, resolved_endpoint.as_deref())
            .await?;
        if s3_credentials.uses_path_style() {
            walg_env.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
        }
        let selector = WalgFetchSelector::new(snapshot_name, target_user_data);
        walg_env.extend(selector.env_entry());

        use bollard::exec::StartExecOptions;
        let walg_env_refs: Vec<&str> = walg_env.iter().map(|s| s.as_str()).collect();

        // Step 1: Fetch backup to a temporary directory while PostgreSQL is still running.
        // We cannot stop PostgreSQL first because it's the container's main process — stopping it
        // would stop the container entirely or leave shared memory blocks behind.
        //
        // IMPORTANT: The temp directory MUST be on the shared volume (/var/lib/postgresql),
        // NOT in /tmp (which is in the container's writable layer). The helper container
        // in step 4 uses `volumes_from` to share the named volume, and it can only see
        // paths on that volume — not the original container's writable layer.
        info!("Fetching WAL-G backup to temporary directory on shared volume");
        let restore_temp = WALG_RESTORE_TEMP;
        let fetch_target = selector.fetch_argument();
        let fetch_cmd_str = Self::walg_fetch_command(restore_temp, &fetch_target);
        let fetch_cmd = vec!["sh", "-c", &fetch_cmd_str];

        let exec = self
            .docker
            .create_exec(
                &container_name,
                CreateExecOptions {
                    cmd: Some(fetch_cmd),
                    attach_stdout: Some(false),
                    attach_stderr: Some(false),
                    env: Some(walg_env_refs.clone()),
                    user: Some("postgres"),
                    ..Default::default()
                },
            )
            .await?;

        self.docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: true,
                    ..Default::default()
                }),
            )
            .await?;

        // Poll for fetch completion. Nothing outside `restore_temp` has been
        // written yet, so a cancellation here stops the fetch and removes it.
        loop {
            if gate.is_cancelled() {
                if let Err(reason) = self
                    .stop_walg_fetch(&container_name, restore_temp, Some(&exec.id))
                    .await
                {
                    return Err(crate::externalsvc::StagedRestoreStillRunning {
                        target: container_name.clone(),
                        reason,
                    }
                    .into());
                }
                return Err(crate::externalsvc::RestoreCancelled {
                    target: container_name.clone(),
                }
                .into());
            }
            let inspect = self.docker.inspect_exec(&exec.id).await?;
            if let Some(running) = inspect.running {
                if !running {
                    if let Some(exit_code) = inspect.exit_code {
                        if exit_code != 0 {
                            let log_output = self
                                .read_container_file(&container_name, "/tmp/walg_restore.log")
                                .await;
                            return Err(EngineError::failed(&self.name, format!("WAL-G backup-fetch failed with exit code {} in container '{}'. Log:\n{}",
                                exit_code,
                                container_name,
                                log_output)));
                        }
                    }
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        info!("WAL-G backup fetched to {}", restore_temp);

        // Step 2: Prepare restored PGDATA for recovery (while PG still runs).
        //
        // WAL-G backup-push uses pg_start_backup/pg_stop_backup, which creates a
        // backup_label referencing WAL segments needed for recovery. PG MUST be
        // able to read at least the WAL that runs from the base backup's redo
        // LSN through the checkpoint at the end of the backup; otherwise it
        // aborts with "could not locate required checkpoint record".
        //
        // Our strategy is identical for plain in-place restore and PITR:
        //
        // a) Add `recovery.signal` — tells PG 12+ to enter recovery mode
        // b) Set `restore_command = '. walg.env && wal-g wal-fetch %f %p'`
        //    — PG will fetch any WAL it needs from S3. This is the
        //    source of truth for WAL during recovery.
        // c) Set a recovery target: `immediate` (plain restore, stops at first
        //    consistency point) or the caller-specified PITR target.
        // d) Set `recovery_target_action = 'promote'` — promote to primary
        //    after recovery.
        //
        // We previously copied `pg_wal` from the running container and used
        // `restore_command='/bin/true'`. That only worked for same-service
        // restores where the running container's pg_wal happened to hold the
        // needed segments. For cross-service restore (e.g., new service, or
        // restoring onto a fresh service) the target container's pg_wal is
        // empty, so PG couldn't locate the checkpoint and the cluster would
        // refuse to start. `wal-g wal-fetch` works for both cases.
        // Write a READ-ONLY credential file for `restore_command`, distinct
        // from the regular `walg.env` that `archive_command` uses for
        // `wal-g wal-push`. This split is load-bearing:
        //
        //   - `walg-restore.env` lives only for the duration of recovery and
        //     points at the SOURCE backup's S3 prefix. `restore_command`
        //     sources it to call `wal-g wal-fetch`.
        //   - `walg.env` (the write-capable one) is NOT written here. A
        //     restored cluster has no business archiving into the source's
        //     prefix — that's how prior failed restores poisoned the source
        //     with stray `00000002.history` / `00000003.history` files,
        //     which then caused every subsequent restore to fail with
        //     "requested timeline N is not a child of this server's history".
        //     The restored cluster's own `walg.env` is created fresh the
        //     first time the user runs a backup of it (via
        //     `enable_wal_archiving`), pointing at the NEW service's prefix.
        self.write_walg_restore_env_file(&container_name, &walg_env)
            .await?;

        let recovery_target_line = postgres_recovery_target_setting(recovery_target);
        // A store reached over the overlay: the server rebuilt after the swap
        // starts straight into recovery, before its routes can be confirmed,
        // so WAL is fetched only once they are.
        let route_marker = self
            .restore_network
            .read()
            .await
            .is_some()
            .then_some(crate::externalsvc::RESTORE_STORE_ROUTED_MARKER);
        let restore_command = walg_restore_command(route_marker, STORE_ROUTE_GATE_SECS);

        // `restore_command` sources the read-only credential file. `archive_command`
        // and `archive_mode` are explicitly disabled so the restored cluster does
        // not push anything back into S3 during recovery — see the walg-restore.env
        // comment block above for why. A cluster member's backup also loses the
        // member's own settings, which would stop it starting as this service
        // (see `standalone_restore`).
        let prepare_script = super::standalone_restore::restore_preparation_script(
            restore_temp,
            &restore_command,
            &recovery_target_line,
        );
        let prepared = crate::externalsvc::exec_util::run_exec_as(
            &self.docker,
            &container_name,
            vec!["sh".to_string(), "-c".to_string(), prepare_script],
            None,
            std::time::Duration::from_secs(120),
            Some("postgres"),
        )
        .await
        .map_err(|error| {
            EngineError::failed(
                &self.name,
                format!(
                    "could not prepare the backup fetched into {restore_temp} in container \
                     '{container_name}' to start as this service: {error}"
                ),
            )
        })?;
        // Recovery refuses a server with fewer connections than the source
        // primary had, and the container's command line sets the value: the
        // restored server starts with at least the source's.
        let source_max_connections =
            super::standalone_restore::source_max_connections(&prepared.output);
        let mut start_config = postgres_config.clone();
        start_config.max_connections = super::standalone_restore::max_connections_for_recovery(
            postgres_config.max_connections,
            source_max_connections,
        );
        if start_config.max_connections != postgres_config.max_connections {
            info!(
                container = %container_name,
                configured = postgres_config.max_connections,
                source = start_config.max_connections,
                "Starting the restored server with the source's max_connections, which is higher \
                 than the service's"
            );
        }

        // Last safe point. Everything so far lives in `restore_temp`; the
        // next step stops the live server. A cancellation recorded before
        // this call wins and the target is left exactly as it was.
        if let Err(cancelled) = gate.begin_target_writes().await {
            // The fetch already exited; only its staged files remain, and the
            // next restore clears them before fetching, so a failed cleanup
            // is logged rather than holding the service.
            if let Err(reason) = self
                .stop_walg_fetch(&container_name, restore_temp, None)
                .await
            {
                warn!(
                    "Cancelled restore of '{}' could not remove its staged files: {}",
                    container_name, reason
                );
            }
            return Err(cancelled.into());
        }

        // Step 3: Stop the container. This cleanly shuts down PostgreSQL (the container's main process)
        // and releases all shared memory.
        //
        // IMPORTANT: Disable the restart policy first. The container has
        // restart_policy=always, so Docker would immediately restart it after stop,
        // preventing the helper container from accessing the shared volume exclusively.
        info!("Disabling restart policy and stopping container for PGDATA swap");
        self.set_restart_policy(&container_name, bollard::models::RestartPolicyNameEnum::NO)
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to disable restart policy: {}", e),
                )
            })?;

        self.docker
            .stop_container(
                &container_name,
                Some(bollard::query_parameters::StopContainerOptions {
                    t: Some(30),
                    signal: None,
                }),
            )
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to stop container for restore: {}", e),
                )
            })?;

        // Step 4: Swap PGDATA in a helper container mounting the same volume:
        // the restored data moves in, the original moves aside.
        info!("Swapping PGDATA via ephemeral container, keeping the original");
        let pgdata_path = Self::get_pgdata_path(&postgres_config.docker_image)?;
        let image = postgres_config.docker_image.clone();
        let failure = match self
            .swap_in_restored(
                &container_name,
                &image,
                &volume_binds,
                &pgdata_path,
                restore_temp,
            )
            .await
        {
            Err(swap) => Some((swap.moved, swap.reason)),
            // Step 5: start the restored data and verify it. Restored PGDATA
            // deliberately suspends continuous archiving: the swap moved the
            // target's write credential aside, recovery uses its separate
            // read-only source credentials, and the container is recreated
            // with archive_mode=off so that survives restarts. A later full
            // backup explicitly restores the pinned write destination and
            // verifies active archiving before it can succeed.
            Ok(()) => match self
                .start_restored(
                    &container_name,
                    &swap_recreate,
                    &start_config,
                    restored_login,
                )
                .await
            {
                Ok(()) => None,
                Err(error) => Some((true, error.to_string())),
            },
        };
        if let Some((moved, reason)) = failure {
            warn!(
                container = %container_name,
                %reason,
                "WAL-G restore failed after the server was stopped; putting the original back"
            );
            // The original data reads nothing from the backup's store: its
            // container is recreated as it was, without joining the restore's
            // network, so a network that failed the restore cannot also keep
            // the original stopped.
            let rollback = self
                .without_restore_network(self.roll_back_swap(
                    &container_name,
                    &image,
                    &volume_binds,
                    &pgdata_path,
                    &swap_recreate,
                    moved,
                    &live_config,
                ))
                .await;
            return Err(EngineError::failed(
                &self.name,
                match rollback {
                    Ok(()) => format!(
                        "the restore into '{container_name}' failed and the original database \
                         was put back unchanged: {reason}"
                    ),
                    Err(rollback) => format!(
                        "the restore into '{container_name}' failed ({reason}), and so did \
                         putting the original back: {rollback}"
                    ),
                },
            ));
        }
        self.drop_kept_original(&container_name).await;

        info!("PostgreSQL WAL-G restore completed successfully");
        Ok(())
    }

    /// Restore from a legacy backup (pre-WAL-G .sql.gz or .pgdump.gz files in S3).
    /// Falls back to the old approach: download from S3, decompress, psql/pg_restore.
    pub(super) async fn restore_from_legacy(
        &self,
        s3_client: &aws_sdk_s3::Client,
        backup_location: &str,
        s3_source: &temps_entities::s3_sources::Model,
        service_config: ServiceConfig,
        gate: &dyn crate::externalsvc::RestoreGate,
    ) -> Result<()> {
        info!("Restoring from legacy backup format: {}", backup_location);

        // Ensure container is running before attempting restore
        self.start().await?;

        let postgres_config = self.get_postgres_config(service_config)?;

        // Stage the backup on disk, file to file, so memory stays constant
        // however large the dump is. The temp dir is owned by this attempt
        // and removed when it drops.
        let staging = tempfile::tempdir().map_err(|e| {
            EngineError::failed(
                &self.name,
                format!(
                    "Failed to create a temp dir to stage PostgreSQL backup {}: {}",
                    backup_location, e
                ),
            )
        })?;
        let compressed_path = staging.path().join("backup.gz");
        let dump_path = staging.path().join("backup.dump");
        crate::externalsvc::restore_staging::download_s3_object_to_file(
            s3_client,
            &s3_source.bucket_name,
            backup_location,
            &compressed_path,
            gate,
        )
        .await?;
        crate::externalsvc::restore_staging::gunzip_file(
            &compressed_path,
            &dump_path,
            &format!("PostgreSQL backup {}", backup_location),
        )
        .await?;
        let _ = tokio::fs::remove_file(&compressed_path).await;

        // Last safe point: the dump is staged on the host and nothing has
        // been loaded yet. The staging dir is removed when it drops.
        gate.begin_target_writes().await?;

        let container_name = self.get_live_container_name(&postgres_config);

        // Detect backup format from the S3 location
        let is_plain_format = backup_location.ends_with(".sql.gz");

        if is_plain_format {
            self.restore_backup_file(
                &self.docker,
                &container_name,
                &dump_path,
                &postgres_config.username,
                &postgres_config.password,
            )
            .await?;
        } else {
            self.restore_custom_backup_file(
                &self.docker,
                &container_name,
                &dump_path,
                &postgres_config.username,
                &postgres_config.password,
            )
            .await?;
        }

        info!("Legacy PostgreSQL restore completed successfully");
        Ok(())
    }
}

/// How long a recovering server's `restore_command` waits for its route to
/// the store. Longer than the route wait itself, which writes the marker.
const STORE_ROUTE_GATE_SECS: u32 = 120;

/// Recovery's `restore_command`: `wal-g wal-fetch` with the restore's
/// read-only credentials. With `route_marker`, it first waits up to
/// `gate_secs` for that file to name its own network namespace (routes
/// confirmed for this start of the container, not an earlier one), and
/// exits 126 if it never does: PostgreSQL
/// reads 1 to 125 as "no such WAL" (the end of the archive, so an unreachable
/// store could promote a database missing its later WAL), but aborts
/// recovery on a status above 125. Single quotes cannot appear: the command
/// is a quoted `postgresql.auto.conf` value.
fn walg_restore_command(route_marker: Option<&str>, gate_secs: u32) -> String {
    let fetch = ". /var/lib/postgresql/walg-restore.env && wal-g wal-fetch %f %p";
    match route_marker {
        None => fetch.to_string(),
        Some(marker) => format!(
            "{}; {fetch}",
            store_route_gate(
                marker,
                crate::externalsvc::RESTORE_NETNS_IDENTITY,
                gate_secs
            )
        ),
    }
}

/// Shell that returns once `marker` holds what `identity` prints (the
/// namespace this process runs in), or exits 126 after `gate_secs`.
fn store_route_gate(marker: &str, identity: &str, gate_secs: u32) -> String {
    let routed = format!("[ -n \"$n\" ] && [ \"$(cat {marker} 2>/dev/null)\" = \"$n\" ]");
    format!(
        "n=$({identity}); i=0; while ! {{ {routed}; }} && [ $i -lt {gate_secs} ]; do sleep 1; \
         i=$((i+1)); done; {routed} || {{ echo \"temps: no route to the backup store after \
         {gate_secs}s\" >&2; exit 126; }}"
    )
}

pub(super) fn postgres_recovery_target_setting(
    recovery_target: Option<&crate::externalsvc::RecoveryTarget>,
) -> String {
    match recovery_target {
        None => "recovery_target = 'immediate'".to_string(),
        Some(crate::externalsvc::RecoveryTarget::Time { time }) => format!(
            // PostgreSQL's recovery_target_time GUC is parsed by a stricter
            // datetime parser than SQL's ::timestamptz cast: it rejects the
            // ISO 8601 'T' separator / 'Z' suffix (`invalid value for
            // parameter "recovery_target_time"`), even though the same
            // string casts fine in a query. Use the space-separated,
            // explicit-offset form Postgres's own output uses, with
            // microsecond precision preserved.
            "recovery_target_time = '{}'",
            time.format("%Y-%m-%d %H:%M:%S%.6f%:z")
        ),
        Some(crate::externalsvc::RecoveryTarget::Xid { xid }) => {
            format!("recovery_target_xid = '{}'", xid.replace('\'', ""))
        }
        Some(crate::externalsvc::RecoveryTarget::Lsn { lsn }) => {
            format!("recovery_target_lsn = '{}'", lsn.replace('\'', ""))
        }
        Some(crate::externalsvc::RecoveryTarget::Name { name }) => {
            format!("recovery_target_name = '{}'", name.replace('\'', ""))
        }
    }
}

/// The line the restore's store check ends with: `<marker><probe status>`.
const RESTORE_PROBE_MARKER: &str = "temps-restore-probe-exit:";

/// The probe's finding from the check's output, or `None` when it reported
/// no status.
fn restore_probe_from_output(
    output: &str,
    timeout_secs: u64,
) -> Option<crate::externalsvc::tcp_probe::ConnectProbe> {
    let (before, status) = output.rsplit_once(RESTORE_PROBE_MARKER)?;
    let exit_code = status.trim().parse().ok()?;
    Some(crate::externalsvc::tcp_probe::ConnectProbe::from_exit(
        exit_code,
        before,
        timeout_secs,
    ))
}

/// Where a restore runs, for its messages.
fn describe_restore_node(node_id: Option<i32>) -> String {
    match node_id {
        Some(node_id) => format!("node {node_id}"),
        None => "the control plane".to_string(),
    }
}

/// Why a restore whose container found `probe` for the store at `endpoint`
/// cannot go on, naming the container, the node and the store; `None` when
/// it can.
fn store_unreachable_reason(
    container_name: &str,
    node_id: Option<i32>,
    endpoint: &str,
    probe: &crate::externalsvc::tcp_probe::ConnectProbe,
    host: &str,
    port: u16,
) -> Option<String> {
    let node = describe_restore_node(node_id);
    probe.is_unreachable().then(|| {
        format!(
            "the restore cannot reach its S3 store at {endpoint} from container \
             '{container_name}' on {node}: {}. Nothing was fetched or changed; make the store \
             reachable from {node} and restore again",
            probe.describe(host, port)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reported in review: a server rebuilt after the swap starts straight
    /// into recovery before its route to the store exists, and a first WAL
    /// fetch that fails is read as the end of the archive. Over the overlay,
    /// recovery now waits for the route, and aborts rather than ends when it
    /// never comes.
    #[test]
    fn recovery_fetches_wal_only_once_the_store_route_is_confirmed() {
        let plain = walg_restore_command(None, 120);
        assert_eq!(
            plain,
            ". /var/lib/postgresql/walg-restore.env && wal-g wal-fetch %f %p"
        );
        let gated = walg_restore_command(Some("/tmp/routed"), 120);
        assert!(
            gated.starts_with("n=$(readlink /proc/self/ns/net); i=0;"),
            "{gated}"
        );
        assert!(gated.ends_with(&plain), "{gated}");
        assert!(
            !gated.contains('\''),
            "it is a single-quoted setting: {gated}"
        );
        // PostgreSQL substitutes every `%`: only `%f` and `%p` may appear.
        assert_eq!(gated.matches('%').count(), 2, "{gated}");

        let dir = tempfile::tempdir().expect("temp dir");
        let marker = dir.path().join("routed");
        let marker = marker.to_str().expect("utf-8 path");
        // This start's namespace, as `readlink /proc/self/ns/net` prints it.
        let identity = "echo 'net:[4026532002]'";
        let run = |gate: String| {
            std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{gate}; echo fetched"))
                .output()
                .expect("sh runs")
        };

        let never_routed = run(store_route_gate(marker, identity, 1));
        assert_eq!(never_routed.status.code(), Some(126), "{never_routed:?}");
        assert!(never_routed.stdout.is_empty(), "nothing is fetched");
        assert!(
            String::from_utf8_lossy(&never_routed.stderr).contains("no route to the backup store"),
            "{never_routed:?}"
        );

        // Left by the container's previous start, whose namespace (and
        // routes) went with the restart: it does not open the gate.
        std::fs::write(marker, b"net:[4026532001]\n").expect("stale marker");
        let stale = run(store_route_gate(marker, identity, 1));
        assert_eq!(stale.status.code(), Some(126), "{stale:?}");
        assert!(stale.stdout.is_empty(), "nothing is fetched");

        std::fs::write(marker, b"net:[4026532002]\n").expect("marker written");
        let routed = run(store_route_gate(marker, identity, 1));
        assert_eq!(routed.status.code(), Some(0), "{routed:?}");
        assert_eq!(String::from_utf8_lossy(&routed.stdout), "fetched\n");
    }

    /// The reported failure: a restore whose container could not reach the
    /// store hung, with nothing saying why. It now fails at once, naming the
    /// container, the node and the store.
    /// Without an endpoint the store is AWS S3 at the address WAL-G resolves
    /// for its region and partition. Probing a guessed `amazonaws.com`
    /// address refused reachable stores in China (`amazonaws.com.cn`); it is
    /// not probed at all, so no exec runs (the container does not exist).
    #[tokio::test]
    async fn a_restore_from_aws_without_an_endpoint_is_not_probed() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            return;
        };
        let service = PostgresService::new("orders-copy".to_string(), Arc::new(docker));
        service
            .require_restore_store_reachable("temps-no-such-container", None)
            .await
            .expect("nothing to probe without an endpoint");
    }

    #[test]
    fn an_unreachable_store_fails_the_restore_naming_the_store_and_node() {
        use crate::externalsvc::tcp_probe::ConnectProbe;
        let timed_out = ConnectProbe::TimedOut { timeout_secs: 10 };
        let reason = store_unreachable_reason(
            "postgres-orders-copy",
            None,
            "http://archive.temps.local:9000",
            &timed_out,
            "archive.temps.local",
            9000,
        )
        .expect("an unreachable store stops the restore");
        assert!(
            reason.contains("http://archive.temps.local:9000"),
            "{reason}"
        );
        assert!(reason.contains("'postgres-orders-copy'"), "{reason}");
        assert!(reason.contains("on the control plane"), "{reason}");
        assert!(reason.contains("within 10 seconds"), "{reason}");

        let refused = ConnectProbe::Failed {
            detail: "Connection refused".to_string(),
        };
        let reason = store_unreachable_reason("c", Some(4), "http://s3:9000", &refused, "s3", 9000)
            .expect("a refused connection stops the restore");
        assert!(reason.contains("on node 4"), "{reason}");
        assert!(reason.contains("Connection refused"), "{reason}");

        assert_eq!(
            restore_probe_from_output("temps-restore-probe-exit:0\n", 10),
            Some(ConnectProbe::Connected)
        );
        assert_eq!(
            restore_probe_from_output(
                "bash: connect: Connection refused\ntemps-restore-probe-exit:1\n",
                10
            ),
            Some(ConnectProbe::Failed {
                detail: "bash: connect: Connection refused".to_string()
            })
        );
        assert_eq!(
            restore_probe_from_output("temps-restore-probe-exit:124", 10),
            Some(ConnectProbe::TimedOut { timeout_secs: 10 })
        );
        assert_eq!(restore_probe_from_output("killed", 10), None);

        for fine in [ConnectProbe::Connected, ConnectProbe::Unavailable] {
            assert_eq!(
                store_unreachable_reason("c", None, "http://s3:9000", &fine, "s3", 9000),
                None
            );
        }
    }

    #[cfg(feature = "docker-tests")]
    use bollard::Docker;
    #[cfg(feature = "docker-tests")]
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn restored_postgres_readiness_retries_transport_and_recovery() {
        let mut answers = std::collections::VecDeque::from([
            Err(sqlx::Error::Io(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            ))),
            Ok(false),
            Ok(true),
        ]);
        wait_for_restored_postgres(
            || std::future::ready(answers.pop_front().unwrap()),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert!(answers.is_empty());
    }

    #[tokio::test]
    async fn restored_postgres_readiness_rejects_permanent_errors_without_retry() {
        let mut attempts = 0;
        let error = wait_for_restored_postgres(
            || {
                attempts += 1;
                std::future::ready(Err(sqlx::Error::Configuration(
                    "invalid database configuration".into(),
                )))
            },
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, sqlx::Error::Configuration(_)));
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn restored_postgres_readiness_stops_at_its_deadline() {
        let result = tokio::time::timeout(
            Duration::from_millis(20),
            wait_for_restored_postgres(|| std::future::ready(Ok(false)), Duration::from_millis(1)),
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn physical_restore_login_errors_explain_which_source_settings_to_use() {
        for code in ["28P01", "28000"] {
            assert!(restore_login_guidance(Some(code))
                .is_some_and(|reason| reason.contains("username and password")));
        }
        assert!(restore_login_guidance(Some("3D000"))
            .is_some_and(|reason| reason.contains("database name")));
        assert_eq!(restore_login_guidance(Some("57P03")), None);
        assert_eq!(restore_login_guidance(None), None);
    }

    #[test]
    fn walg_fetch_abort_script_kills_the_recorded_fetch_and_removes_staged_data() {
        let script = PostgresService::walg_fetch_abort_script("/var/lib/postgresql/restore_temp");

        assert!(script.contains(&format!("pid=$(cat {})", WALG_FETCH_PID_FILE)));
        assert!(script.contains("kill \"$pid\""));
        assert!(
            script.contains(
                "rm -rf /var/lib/postgresql/restore_temp /var/lib/postgresql/walg-restore.env"
            ),
            "{script}"
        );
        // It must never touch the live data directory.
        assert!(
            !script.contains("PGDATA") && !script.contains("/data"),
            "{script}"
        );
    }

    /// Runs the real stop script against a local stand-in fetch, started the
    /// way the restore starts WAL-G (`cmd & echo $! > pidfile; wait $!`, so
    /// the wrapping shell reaps it): the fetch must be confirmed gone (exit
    /// 0) and only then the staged data removed.
    #[cfg(unix)]
    fn run_abort_script(fetch_cmd: &str, tag: &str) -> (std::process::ExitStatus, bool) {
        let dir = std::env::temp_dir().join(format!("walg-abort-{}-{}", tag, std::process::id()));
        let staged = dir.join("restore_temp");
        std::fs::create_dir_all(&staged).expect("create staged dir");
        let pid_file = dir.join("walg_fetch.pid");
        let mut wrapper = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "{} & echo $! > {}; wait $!",
                fetch_cmd,
                pid_file.display()
            ))
            .spawn()
            .expect("spawn stand-in fetch");
        for _ in 0..100 {
            if std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let script = PostgresService::walg_fetch_abort_script_with(
            &staged.display().to_string(),
            &pid_file.display().to_string(),
        );
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run abort script");
        let _ = wrapper.wait();
        let staged_left = staged.exists();
        let _ = std::fs::remove_dir_all(&dir);
        (status, staged_left)
    }

    /// REGRESSION (Greptile on #1295): a cancelled download must be
    /// confirmed stopped before the run is released.
    #[cfg(unix)]
    #[test]
    fn abort_script_confirms_the_fetch_is_gone_before_deleting_staged_data() {
        let (status, staged_left) = run_abort_script("sh -c 'sleep 60; :' backup-fetch", "term");
        assert!(status.success(), "{status:?}");
        assert!(
            !staged_left,
            "staged data must be removed once the fetch is gone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn abort_script_escalates_to_sigkill_for_a_fetch_that_ignores_sigterm() {
        let (status, staged_left) = run_abort_script(
            "sh -c \"trap '' TERM; while :; do sleep 1; done\" backup-fetch",
            "kill",
        );
        assert!(status.success(), "{status:?}");
        assert!(!staged_left);
    }

    /// REGRESSION (Greptile on #1295): a PID file left behind may name a
    /// process that is no longer the fetch (a reused PID, e.g. a PostgreSQL
    /// backend). It must never be signalled; the stale file is just removed.
    #[cfg(unix)]
    #[test]
    fn abort_script_never_signals_a_reused_pid() {
        let dir = std::env::temp_dir().join(format!("walg-abort-stale-{}", std::process::id()));
        let staged = dir.join("restore_temp");
        std::fs::create_dir_all(&staged).expect("create staged dir");
        let pid_file = dir.join("walg_fetch.pid");
        let mut unrelated = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn unrelated process");
        std::fs::write(&pid_file, unrelated.id().to_string()).expect("write stale pid");
        let script = PostgresService::walg_fetch_abort_script_with(
            &staged.display().to_string(),
            &pid_file.display().to_string(),
        );
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run abort script");
        let still_alive = unrelated
            .try_wait()
            .expect("poll unrelated process")
            .is_none();
        let _ = unrelated.kill();
        let _ = unrelated.wait();
        let staged_left = staged.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success(), "{status:?}");
        assert!(
            still_alive,
            "an unrelated process with the recorded PID was killed"
        );
        assert!(!staged_left);
    }

    /// REGRESSION (Greptile on #1295): a finished fetch must not leave its
    /// PID file behind for a later stop to act on.
    #[test]
    fn walg_fetch_removes_its_pid_file_when_it_exits() {
        let command = PostgresService::walg_fetch_command(WALG_RESTORE_TEMP, "LATEST");
        let wait = command.find("wait $!").expect("waits for the fetch");
        let cleanup = command
            .find(&format!("rm -f {}", WALG_FETCH_PID_FILE))
            .expect("removes the pid file");
        assert!(wait < cleanup, "{command}");
        assert!(
            command.ends_with("exit $rc; }"),
            "keeps the fetch exit code: {command}"
        );
    }

    /// Runs the real fetch command for `selector` against a stand-in `wal-g`
    /// that applies WAL-G's own argument check: a backup name together with
    /// target user data (by flag or by its `WALG_FETCH_TARGET_USER_DATA`
    /// setting) is refused. Returns the stand-in's exit code.
    #[cfg(unix)]
    fn run_fetch_against_walg_argument_check(selector: WalgFetchSelector<'_>) -> Option<i32> {
        let dir = std::env::temp_dir().join(format!(
            "walg-select-{}-{}",
            std::process::id(),
            selector.fetch_argument().len()
        ));
        std::fs::create_dir_all(&dir).expect("create dir");
        let stand_in = dir.join("wal-g");
        std::fs::write(
            &stand_in,
            "#!/bin/sh\n\
             shift 2\n\
             name=''; user_data=\"$WALG_FETCH_TARGET_USER_DATA\"\n\
             while [ $# -gt 0 ]; do case \"$1\" in \
             --target-user-data) user_data=\"$2\"; shift 2;; \
             *) name=\"$1\"; shift;; esac; done\n\
             if [ -n \"$name\" ] && [ -n \"$user_data\" ]; then exit 1; fi\n\
             if [ -z \"$name\" ] && [ -z \"$user_data\" ]; then exit 2; fi\n\
             exit 0\n",
        )
        .expect("write stand-in");
        let command = PostgresService::walg_fetch_command(
            &dir.join("t").display().to_string(),
            &selector.fetch_argument(),
        )
        .replace(
            "wal-g backup-fetch",
            &format!("sh {} backup-fetch", stand_in.display()),
        )
        .replace(
            "/tmp/walg_restore.log",
            &dir.join("log").display().to_string(),
        )
        .replace(WALG_FETCH_PID_FILE, &dir.join("pid").display().to_string());
        let mut process = std::process::Command::new("sh");
        process
            .arg("-c")
            .arg(&command)
            .env_remove("WALG_FETCH_TARGET_USER_DATA");
        if let Some(entry) = selector.env_entry() {
            let (name, value) = entry.split_once('=').expect("NAME=value");
            process.env(name, value);
        }
        let status = process.status().expect("run fetch command");
        let _ = std::fs::remove_dir_all(&dir);
        status.code()
    }

    #[cfg(unix)]
    #[test]
    fn a_tracked_snapshot_fetches_by_name_without_also_selecting_user_data() {
        // A tracked backup knows both its exact base name and its user data.
        // WAL-G reads `WALG_FETCH_TARGET_USER_DATA` as its own setting and
        // refuses a fetch that also names a backup, so exactly one is passed.
        let both = WalgFetchSelector::new(Some("base_0001"), Some(r#"{"backup_uuid":"u-1"}"#));
        assert_eq!(both, WalgFetchSelector::Snapshot("base_0001"));
        assert_eq!(both.env_entry(), None);
        assert_eq!(run_fetch_against_walg_argument_check(both), Some(0));

        let by_user_data = WalgFetchSelector::new(None, Some(r#"{"backup_uuid":"u-1"}"#));
        assert_eq!(run_fetch_against_walg_argument_check(by_user_data), Some(0));
        assert!(!FETCH_TARGET_USER_DATA_ENV.starts_with("WALG_"));

        assert_eq!(
            run_fetch_against_walg_argument_check(WalgFetchSelector::new(None, None)),
            Some(0)
        );
    }

    #[cfg(unix)]
    #[test]
    fn walg_fetch_command_runs_and_cleans_up_its_pid_file() {
        // The real command with `wal-g` replaced by a stand-in that fails, run
        // against a temp dir: the pid file is gone and the exit code kept.
        let dir = std::env::temp_dir().join(format!("walg-fetch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let pid_file = dir.join("walg_fetch.pid");
        let command =
            PostgresService::walg_fetch_command(&dir.join("t").display().to_string(), "LATEST")
                .replace("wal-g backup-fetch", "false")
                .replace(
                    "/tmp/walg_restore.log",
                    &dir.join("log").display().to_string(),
                )
                .replace(WALG_FETCH_PID_FILE, &pid_file.display().to_string());
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .status()
            .expect("run fetch command");
        let pid_file_left = pid_file.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status.code(), Some(1), "the fetch's exit code is kept");
        assert!(
            !pid_file_left,
            "the pid file must be removed when the fetch exits"
        );
    }

    #[test]
    fn abort_script_refuses_to_delete_while_the_fetch_survives() {
        let script = PostgresService::walg_fetch_abort_script("/var/lib/postgresql/restore_temp");
        assert!(script.contains("kill -9"), "{script}");
        // The deletion only runs after the liveness check that exits 3.
        let survives = script.find("exit 3").expect("exit 3 when still alive");
        let delete = script.find("rm -rf").expect("rm -rf");
        assert!(survives < delete, "{script}");
    }

    #[test]
    fn recovery_target_setting_preserves_fractional_seconds() {
        let target = chrono::DateTime::parse_from_rfc3339("2026-09-02T17:11:48.133085Z")
            .expect("test timestamp must parse")
            .with_timezone(&chrono::Utc);

        assert_eq!(
            postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                time: target,
            })),
            "recovery_target_time = '2026-09-02 17:11:48.133085+00:00'"
        );
    }

    #[test]
    fn recovery_target_setting_keeps_exact_whole_second_boundary() {
        let target = chrono::DateTime::parse_from_rfc3339("2026-09-02T17:11:48Z")
            .expect("test timestamp must parse")
            .with_timezone(&chrono::Utc);

        assert_eq!(
            postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                time: target,
            })),
            "recovery_target_time = '2026-09-02 17:11:48.000000+00:00'"
        );
    }

    #[test]
    fn recovery_target_setting_preserves_microsecond_boundaries() {
        for (input, expected) in [
            (
                "2026-09-02T17:11:48.000001Z",
                "2026-09-02 17:11:48.000001+00:00",
            ),
            (
                "2026-09-02T17:11:48.999999Z",
                "2026-09-02 17:11:48.999999+00:00",
            ),
        ] {
            let target = chrono::DateTime::parse_from_rfc3339(input)
                .expect("test timestamp must parse")
                .with_timezone(&chrono::Utc);
            assert_eq!(
                postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                    time: target
                })),
                format!("recovery_target_time = '{expected}'")
            );
        }
    }

    #[test]
    fn recovery_target_setting_never_emits_iso8601_t_or_z() {
        // Regression test: PostgreSQL's recovery_target_time GUC rejects the
        // ISO 8601 'T' date/time separator and 'Z' UTC suffix with
        // `FATAL: configuration file "postgresql.auto.conf" contains errors`
        // / `invalid value for parameter "recovery_target_time"`, even
        // though the identical string parses fine via `::timestamptz` in
        // SQL. Confirmed against a real postgres:18-bookworm container.
        let target = chrono::DateTime::parse_from_rfc3339("2026-09-02T17:11:48.133085Z")
            .expect("test timestamp must parse")
            .with_timezone(&chrono::Utc);
        let setting =
            postgres_recovery_target_setting(Some(&crate::externalsvc::RecoveryTarget::Time {
                time: target,
            }));
        assert!(
            !setting.contains('T'),
            "must not use ISO 8601 'T' separator: {setting}"
        );
        assert!(
            !setting.contains('Z'),
            "must not use ISO 8601 'Z' UTC suffix: {setting}"
        );
    }

    // -----------------------------------------------------------------
    // shared_preload_libraries_for_image
    // -----------------------------------------------------------------
    //
    // Regression coverage for the bug where this value was unconditionally
    // overwritten to just "pg_stat_statements", silently dropping any
    // image-required library (e.g. TimescaleDB requires "timescaledb" to be
    // preloaded for hypertables' background workers, continuous aggregates,
    // and compression policies to function at all).

    /// The check runs in the restoring container itself, before anything is
    /// fetched: a closed port fails it within seconds with the store named;
    /// a listening one lets the restore go on.
    #[tokio::test]
    #[cfg(feature = "docker-tests")]
    async fn a_restore_checks_the_store_from_its_container_before_fetching() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let image = "postgres:17-alpine";
        if crate::utils::pull_image_with_retry(&docker, image, None)
            .await
            .is_err()
        {
            println!("Could not pull {image}, skipping");
            return;
        }
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let container = format!("temps-restore-reach-test-{suffix}");
        if docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&container)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some(image.to_string()),
                    env: Some(vec!["POSTGRES_PASSWORD=reach-test".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .is_err()
        {
            println!("Could not create the test Postgres, skipping");
            return;
        }
        let docker = Arc::new(docker);
        let outcome = async {
            docker
                .start_container(
                    &container,
                    None::<bollard::query_parameters::StartContainerOptions>,
                )
                .await
                .map_err(|error| format!("start: {error}"))?;
            let service = PostgresService::new("orders-copy".to_string(), docker.clone());
            let started = std::time::Instant::now();
            let refused = service
                .require_restore_store_reachable(&container, Some("http://127.0.0.1:1"))
                .await
                .err()
                .ok_or("a closed port must stop the restore")?
                .to_string();
            if started.elapsed() > Duration::from_secs(30) {
                return Err(format!("the check took {:?}", started.elapsed()));
            }
            for expected in [
                "orders-copy",
                "127.0.0.1:1",
                &container,
                "the control plane",
            ] {
                if !refused.contains(expected) {
                    return Err(format!("'{expected}' missing from: {refused}"));
                }
            }
            // The server's own port, once it listens.
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            loop {
                match service
                    .require_restore_store_reachable(&container, Some("http://127.0.0.1:5432"))
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(error) if std::time::Instant::now() > deadline => {
                        return Err(format!("a listening port must pass: {error}"))
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
                }
            }
        }
        .await;
        let _ = docker
            .remove_container(
                &container,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;
        if let Err(error) = outcome {
            panic!("{error}");
        }
    }

    /// pg_dump restores (the in-place path for every non-WAL-G Postgres
    /// backup) stream the staged dump into the container: constant memory,
    /// and the staging file lives in the OS default temp dir, which a Docker
    /// daemon in a VM (Colima, Docker Desktop) cannot see.
    #[tokio::test]
    #[cfg(feature = "docker-tests")]
    async fn pg_dump_restores_stream_staged_files_into_the_container() {
        use crate::externalsvc::exec_util::run_exec;
        use futures::StreamExt;
        use std::io::Read;

        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let image = "postgres:17-alpine";
        if crate::utils::pull_image_with_retry(&docker, image, None)
            .await
            .is_err()
        {
            println!("Could not pull {image}, skipping");
            return;
        }
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let container = format!("temps-pgdump-restore-test-{suffix}");
        let password = "restore-test-pw";
        if docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&container)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some(image.to_string()),
                    env: Some(vec![format!("POSTGRES_PASSWORD={password}")]),
                    ..Default::default()
                },
            )
            .await
            .is_err()
        {
            println!("Could not create the test Postgres, skipping");
            return;
        }
        let _ = docker
            .start_container(
                &container,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await;

        let timeout = Duration::from_secs(60);
        let psql = |sql: &str| {
            vec![
                "psql".to_string(),
                "-U".to_string(),
                "postgres".to_string(),
                "-tAc".to_string(),
                sql.to_string(),
            ]
        };
        let outcome: anyhow::Result<(String, String)> = async {
            let mut ready = false;
            for _ in 0..60 {
                if let Ok(r) = run_exec(&docker, &container, psql("SELECT 1"), None, timeout).await {
                    if r.output.trim().ends_with('1') {
                        ready = true;
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            anyhow::ensure!(ready, "test Postgres never became ready");
            let service = PostgresService::new(format!("pgdump-test-{suffix}"), Arc::new(docker.clone()));

            // Plain SQL dump, staged in the default temp dir.
            let staging = tempfile::tempdir()?;
            let sql_path = staging.path().join("backup.dump");
            std::fs::write(
                &sql_path,
                "CREATE TABLE plain_items (n int);\nINSERT INTO plain_items VALUES (1), (2), (3);\n",
            )?;
            service
                .restore_backup_file(&docker, &container, &sql_path, "postgres", password)
                .await?;
            let plain = run_exec(&docker, &container, psql("SELECT count(*) FROM plain_items"), None, timeout)
                .await?
                .output;

            // Custom-format dump: produce one, take it out, drop the table,
            // then restore it from a host file.
            run_exec(&docker, &container, psql("CREATE TABLE custom_items AS SELECT generate_series(1, 5) AS n"), None, timeout).await?;
            run_exec(
                &docker,
                &container,
                vec!["pg_dump".into(), "-U".into(), "postgres".into(), "-Fc".into(), "-t".into(), "custom_items".into(), "-f".into(), "/tmp/custom.pgdump".into()],
                None,
                timeout,
            )
            .await?;
            let mut tar_bytes = Vec::new();
            let mut stream = docker.download_from_container(
                &container,
                Some(
                    bollard::query_parameters::DownloadFromContainerOptionsBuilder::new()
                        .path("/tmp/custom.pgdump")
                        .build(),
                ),
            );
            while let Some(chunk) = stream.next().await {
                tar_bytes.extend_from_slice(&chunk?);
            }
            let mut archive = tar::Archive::new(tar_bytes.as_slice());
            let mut entry = archive
                .entries()?
                .next()
                .ok_or_else(|| anyhow::anyhow!("empty pg_dump download"))??;
            let mut dump = Vec::new();
            entry.read_to_end(&mut dump)?;
            let custom_path = staging.path().join("custom.pgdump");
            std::fs::write(&custom_path, &dump)?;
            run_exec(&docker, &container, psql("DROP TABLE custom_items"), None, timeout).await?;
            service
                .restore_custom_backup_file(&docker, &container, &custom_path, "postgres", password)
                .await?;
            let custom = run_exec(&docker, &container, psql("SELECT count(*) FROM custom_items"), None, timeout)
                .await?
                .output;

            // ON_ERROR_STOP: a dump whose statement fails fails the restore,
            // and nothing after that statement is applied.
            let failing_path = staging.path().join("failing.dump");
            std::fs::write(
                &failing_path,
                "CREATE TABLE before_failure (n int);\nSELECT 1/0;\nCREATE TABLE after_failure (n int);\n",
            )?;
            let refused = service
                .restore_backup_file(&docker, &container, &failing_path, "postgres", password)
                .await;
            anyhow::ensure!(refused.is_err(), "a dump with a failing statement restored successfully");
            let after = run_exec(&docker, &container, psql("SELECT to_regclass('after_failure') IS NULL"), None, timeout)
                .await?
                .output;
            anyhow::ensure!(after.trim().ends_with('t'), "psql went on past the failed statement: {after}");

            // A whole-cluster dump (`pg_dumpall --clean --if-exists`, the
            // backup format) restores over the live server while an
            // application holds the database open.
            run_exec(&docker, &container, psql("CREATE DATABASE orders"), None, timeout).await?;
            let project_role = "temps_project_00000000000000000000000000000001";
            run_exec(
                &docker,
                &container,
                psql(&format!(
                    "CREATE ROLE temps_project_login_guard NOLOGIN;
                     CREATE ROLE {project_role} LOGIN;
                     GRANT temps_project_login_guard TO {project_role};
                     ALTER DATABASE orders OWNER TO {project_role};"
                )),
                None,
                timeout,
            )
            .await?;
            let orders = |sql: &str| {
                vec!["psql".to_string(), "-U".to_string(), "postgres".to_string(), "-d".to_string(), "orders".to_string(), "-tAc".to_string(), sql.to_string()]
            };
            run_exec(&docker, &container, orders("CREATE TABLE t AS SELECT generate_series(1, 4) AS n"), None, timeout).await?;
            run_exec(
                &docker,
                &container,
                vec!["sh".into(), "-c".into(), "pg_dumpall -U postgres --clean --if-exists > /tmp/cluster.sql".into()],
                None,
                timeout,
            )
            .await?;
            run_exec(&docker, &container, orders("INSERT INTO t VALUES (99)"), None, timeout).await?;
            let mut tar_bytes = Vec::new();
            let mut stream = docker.download_from_container(
                &container,
                Some(
                    bollard::query_parameters::DownloadFromContainerOptionsBuilder::new()
                        .path("/tmp/cluster.sql")
                        .build(),
                ),
            );
            while let Some(chunk) = stream.next().await {
                tar_bytes.extend_from_slice(&chunk?);
            }
            let mut archive = tar::Archive::new(tar_bytes.as_slice());
            let mut entry = archive
                .entries()?
                .next()
                .ok_or_else(|| anyhow::anyhow!("empty pg_dumpall download"))??;
            let mut cluster = Vec::new();
            entry.read_to_end(&mut cluster)?;
            let cluster_path = staging.path().join("cluster.dump");
            std::fs::write(&cluster_path, &cluster)?;
            let session = docker
                .create_exec(
                    &container,
                    bollard::exec::CreateExecOptions {
                        cmd: Some(vec!["psql", "-U", "postgres", "-d", "orders", "-c", "SELECT pg_sleep(120)"]),
                        ..Default::default()
                    },
                )
                .await?;
            docker
                .start_exec(
                    &session.id,
                    Some(bollard::exec::StartExecOptions {
                        detach: true,
                        ..Default::default()
                    }),
                )
                .await?;
            for _ in 0..30 {
                let open = run_exec(&docker, &container, psql("SELECT count(*) FROM pg_stat_activity WHERE datname = 'orders'"), None, timeout)
                    .await?
                    .output;
                if open.trim().ends_with('1') {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            service
                .restore_backup_file(&docker, &container, &cluster_path, "postgres", password)
                .await?;
            let restored = run_exec(&docker, &container, orders("SELECT string_agg(n::text, ',' ORDER BY n) FROM t"), None, timeout)
                .await?
                .output;
            anyhow::ensure!(restored.trim().ends_with("1,2,3,4"), "the cluster dump was not restored as dumped: {restored}");
            let allowed = run_exec(&docker, &container, psql("SELECT bool_and(datallowconn) FROM pg_database WHERE datname <> 'template0'"), None, timeout)
                .await?
                .output;
            anyhow::ensure!(allowed.trim().ends_with('t'), "a restored database refuses connections: {allowed}");
            let as_project = |database: &str| {
                ["psql", "-Xw", "-U", project_role, "-d", database, "-tAc", "SELECT 1"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            };
            run_exec(&docker, &container, as_project("orders"), None, timeout).await?;
            let peer = run_exec(&docker, &container, as_project("postgres"), None, timeout).await;
            anyhow::ensure!(
                matches!(&peer, Err(EngineError::ContainerExec { reason, .. }) if reason.contains("pg_hba.conf rejects connection")),
                "the restored project login was not rejected by the database connection rules: {peer:?}"
            );
            let failing_cluster = staging.path().join("failing-cluster.dump");
            std::fs::write(
                &failing_cluster,
                format!("{}\nSELECT 1 / 0;\n", crate::dump_filter::PG_DUMPALL_HEADER),
            )?;
            let failure = service
                .restore_backup_file(&docker, &container, &failing_cluster, "postgres", password)
                .await;
            anyhow::ensure!(failure.is_err(), "an invalid cluster dump restored successfully");
            run_exec(&docker, &container, as_project("orders"), None, timeout).await?;
            let peer = run_exec(&docker, &container, as_project("postgres"), None, timeout).await;
            anyhow::ensure!(
                matches!(&peer, Err(EngineError::ContainerExec { reason, .. }) if reason.contains("pg_hba.conf rejects connection")),
                "failed replay weakened project login restrictions: {peer:?}"
            );
            Ok((plain, custom))
        }
        .await;

        let _ = docker
            .remove_container(
                &container,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;

        let (plain, custom) = outcome.expect("pg_dump restore round trip");
        assert_eq!(plain.trim(), "3", "plain-format restore");
        assert_eq!(custom.trim(), "5", "custom-format restore");
    }

    // ── #1415: replacing the container never loses the data ─────────────
    //
    // Each test builds a container named exactly like a managed service's
    // (`postgres-<name>`) in a shape some release, import or operator could
    // have produced, seeds it, and drives the real provider path. The
    // outcome is either a refusal with the container and data untouched, or a
    // recreate that keeps the same cluster.
}
