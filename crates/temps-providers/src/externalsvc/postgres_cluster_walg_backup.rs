// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node half of a WAL-G base backup of a PostgreSQL HA cluster
//! (pg_auto_failover): everything the backup does to the primary's
//! container. The control plane runs it with its own Docker client for a
//! member it hosts; the agent of the worker that runs the primary runs the
//! same function with that node's client (the cluster's members are placed
//! on any node, and only that node's Docker can reach the container).
//!
//! 1. Refuse to start while a `wal-g backup-push` still runs in the
//!    container.
//! 2. Check that the container can open a TCP connection to the S3 store
//!    (bounded by [`CONNECT_PROBE_TIMEOUT_SECS`]): a store it cannot reach
//!    fails the backup in seconds, not after WAL-G's minutes of retries.
//! 3. Run [`CLUSTER_BACKUP_SCRIPT`]: `wal-g backup-push` of the member's data
//!    directory, against the member's own port, followed by the WAL the
//!    backup needs to reach a consistent state, held meanwhile by a
//!    temporary replication slot.
//! 4. Read `pg_current_wal_lsn()`.
//!
//! Unlike a standalone service, the member is never recreated or restarted
//! and its archiving is never changed: pg_auto_failover owns it and runs it
//! with `archive_mode` off. That is why the backup carries its own WAL: a
//! bare base backup cannot be restored ("could not locate required checkpoint
//! record"). It restores to the end of the backup; there is no continuous
//! archive, so no point-in-time recovery.
//!
//! A cancelled backup is stopped inside the container too ([`stop_backup`]):
//! dropping the exec stream alone leaves WAL-G uploading.

use std::sync::Arc;

use bollard::Docker;
use temps_service_protocol::{PostgresClusterWalgBackupRequest, PostgresWalgBackupResult};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::postgres_walg_backup::{
    backup_push_env_on_port, current_wal_lsn, node_s3, refuse_overlapping_backup_push,
    repair_pgdata_ownership, run_walg_exec, run_walg_exec_as, walg_prefix, PostgresLogin,
    WalgBaseBackupError, WalgBaseBackupOutcome, WalgExecOutput, POSTGRES_OS_USER,
};
use super::tcp_probe::{
    connect_probe_script, endpoint_host_port, probe_env, ConnectProbe, CONNECT_PROBE_TIMEOUT_SECS,
};
use super::S3Credentials;

/// The script a cluster base backup runs in the member's container: see its
/// own header and the module documentation.
pub const CLUSTER_BACKUP_SCRIPT: &str = include_str!("postgres_cluster_walg_backup.sh");

/// The line [`CLUSTER_BACKUP_SCRIPT`] ends with once the backup's WAL is in
/// the repository: `temps-wal-range: <first segment> <last segment> <count>`.
pub const WAL_RANGE_MARKER: &str = "temps-wal-range: ";

/// How long a cancelled backup's script is given to stop after `TERM`
/// before it is killed.
const STOP_GRACE_SECS: u64 = 20;

/// Upper bound of the exec that stops a cancelled backup.
const STOP_EXEC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(STOP_GRACE_SECS + 15);

/// Where every cluster data member keeps its data. The member containers
/// run pg_autoctl with this path, which is NOT the image's `PGDATA` env
/// (`/var/lib/postgresql/<major>/docker`), so the image's cannot be trusted.
pub const CLUSTER_PGDATA: &str = "/var/lib/postgresql/pgdata";

/// One WAL-G base backup of an HA cluster, from one of its data members.
/// No `Debug`: it holds the login's password and the S3 secret key.
#[derive(Clone)]
pub struct ClusterWalgBaseBackup {
    pub service_id: i32,
    /// The cluster service's name: the WAL-G prefix follows from it.
    pub service: String,
    /// The member's container.
    pub container_name: String,
    /// The port PostgreSQL listens on inside the member's container.
    pub pg_port: i32,
    pub login: PostgresLogin,
    pub s3: S3Credentials,
    pub backup_uuid: String,
}

/// The environment of a cluster member's backup: the standalone
/// `backup-push` one, against the member's port and data directory, plus
/// the slot and pid file [`CLUSTER_BACKUP_SCRIPT`] uses.
pub fn cluster_backup_push_env(
    prefix: &str,
    s3: &S3Credentials,
    login: &PostgresLogin,
    pg_port: i32,
    backup_uuid: &str,
    container_endpoint: Option<String>,
) -> Vec<String> {
    let mut env =
        backup_push_env_on_port(prefix, s3, login, pg_port, backup_uuid, container_endpoint);
    env.push(format!("PGDATA={CLUSTER_PGDATA}"));
    env.push(format!(
        "TEMPS_BACKUP_SLOT={}",
        backup_slot_name(backup_uuid)
    ));
    env.push(format!(
        "TEMPS_BACKUP_PIDFILE={}",
        backup_pidfile(backup_uuid)
    ));
    env
}

/// The backup's id as it may appear in a slot name or a path: lower-case
/// ASCII letters and digits, at most 40 of them.
fn backup_token(backup_uuid: &str) -> String {
    let token: String = backup_uuid
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .take(40)
        .collect();
    if token.is_empty() {
        "unnamed".to_string()
    } else {
        token
    }
}

/// The temporary replication slot that holds the backup's WAL. A slot name
/// is at most 63 lower-case letters, digits and underscores.
pub fn backup_slot_name(backup_uuid: &str) -> String {
    format!("temps_backup_{}", backup_token(backup_uuid))
}

/// Where the backup's script writes its pid, inside the member's container.
pub fn backup_pidfile(backup_uuid: &str) -> String {
    format!("/tmp/temps-walg-backup-{}.pid", backup_token(backup_uuid))
}

/// The WAL range a backup's script pushed, from its output:
/// `(first segment, last segment, count)`.
pub fn pushed_wal_range(stdout: &str) -> Option<(String, String, u64)> {
    let line = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(WAL_RANGE_MARKER))?;
    let mut fields = line.split_whitespace();
    let first = fields.next()?.to_string();
    let last = fields.next()?.to_string();
    let count = fields.next()?.parse().ok()?;
    Some((first, last, count))
}

/// Check, from inside `container_name`, that it can open a TCP connection to
/// the store WAL-G will use: `endpoint`, or AWS S3 in `region` without one.
/// A container without bash or nc cannot tell, and the backup goes ahead.
async fn require_store_reachable(
    docker: &Docker,
    service_id: i32,
    container_name: &str,
    endpoint: Option<&str>,
    region: &str,
    cancel: &CancellationToken,
) -> Result<(), WalgBaseBackupError> {
    let endpoint = endpoint
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
    let Some((host, port)) = endpoint_host_port(&endpoint) else {
        return Err(WalgBaseBackupError::StoreUnreachable {
            service_id,
            container: container_name.to_string(),
            detail: format!("its endpoint '{endpoint}' cannot be parsed"),
        });
    };
    let output = run_walg_exec(
        docker,
        container_name,
        &connect_probe_script(CONNECT_PROBE_TIMEOUT_SECS),
        &probe_env(&host, port),
        cancel,
    )
    .await?;
    let probe = ConnectProbe::from_exit(
        output.exit_code,
        &format!("{}{}", output.stdout, output.stderr),
        CONNECT_PROBE_TIMEOUT_SECS,
    );
    if probe.is_unreachable() {
        return Err(WalgBaseBackupError::StoreUnreachable {
            service_id,
            container: container_name.to_string(),
            detail: probe.describe(&host, port),
        });
    }
    if probe == ConnectProbe::Unavailable {
        warn!(
            service_id,
            container = %container_name,
            "{}; starting the backup",
            probe.describe(&host, port)
        );
    }
    Ok(())
}

/// Stop the backup `backup_uuid` that [`CLUSTER_BACKUP_SCRIPT`] runs in
/// `container_name`: `TERM` (its trap closes the session that holds the slot
/// and stops WAL-G, killing it if it ignores `TERM`), then, after
/// [`STOP_GRACE_SECS`], `KILL` for its running WAL-G and then (once the
/// script, still alive, has reaped it) for the script. Killing the script
/// also ends the session: only it holds the session's input.
/// Best effort and bounded; nothing to do when it already ended.
pub async fn stop_backup(
    docker: &Docker,
    service_id: i32,
    container_name: &str,
    backup_uuid: &str,
) {
    let script = format!(
        "pid=$(cat \"$TEMPS_BACKUP_PIDFILE\" 2>/dev/null) || exit 0; \
         kill -TERM \"$pid\" 2>/dev/null || exit 0; \
         waited=0; \
         while [ -f \"$TEMPS_BACKUP_PIDFILE\" ] && [ \"$waited\" -lt {ticks} ]; do \
           sleep 0.2; waited=$((waited + 1)); \
         done; \
         if [ -f \"$TEMPS_BACKUP_PIDFILE\" ]; then \
           kill -KILL \"$(cat \"$TEMPS_BACKUP_PIDFILE.child\" 2>/dev/null)\" 2>/dev/null; \
           sleep 0.5; \
           kill -KILL \"$pid\" 2>/dev/null; \
           rm -f \"$TEMPS_BACKUP_PIDFILE\" \"$TEMPS_BACKUP_PIDFILE.child\"; echo killed; \
         else echo stopped; fi",
        ticks = STOP_GRACE_SECS * 5
    );
    let env = [format!(
        "TEMPS_BACKUP_PIDFILE={}",
        backup_pidfile(backup_uuid)
    )];
    // The backup's own token is cancelled already; this exec must run.
    let stopped = tokio::time::timeout(
        STOP_EXEC_TIMEOUT,
        run_walg_exec(
            docker,
            container_name,
            &script,
            &env,
            &CancellationToken::new(),
        ),
    )
    .await;
    match stopped {
        Ok(Ok(output)) => info!(
            service_id,
            container = %container_name,
            backup_uuid,
            outcome = output.stdout.trim(),
            "Stopped the cancelled cluster WAL-G backup in the member's container"
        ),
        Ok(Err(error)) => warn!(
            service_id,
            container = %container_name,
            backup_uuid,
            %error,
            "Could not stop the cancelled cluster WAL-G backup in the member's container; it \
             runs to its end"
        ),
        Err(_) => warn!(
            service_id,
            container = %container_name,
            backup_uuid,
            timeout_secs = STOP_EXEC_TIMEOUT.as_secs(),
            "Stopping the cancelled cluster WAL-G backup did not finish in time; it may run to \
             its end"
        ),
    }
}

/// Stops a cluster backup's script in its container ([`stop_backup`]) when
/// dropped armed: the future running it was dropped, so nothing else will.
struct StopOnDrop {
    stop: Option<(Docker, i32, String, String)>,
}

impl StopOnDrop {
    fn disarm(mut self) {
        self.stop = None;
    }

    async fn stop_now(mut self) {
        if let Some((docker, service_id, container, backup_uuid)) = self.stop.take() {
            stop_backup(&docker, service_id, &container, &backup_uuid).await;
        }
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let Some((docker, service_id, container, backup_uuid)) = self.stop.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    stop_backup(&docker, service_id, &container, &backup_uuid).await;
                });
            }
            Err(_) => warn!(
                service_id,
                container = %container,
                backup_uuid,
                "A cluster WAL-G backup was abandoned outside a runtime and cannot be stopped; \
                 it runs to its end in the member's container"
            ),
        }
    }
}

/// Whether the backup's exec is known to have ended: it exited (an exit
/// code was read) or was never created. A cancel, a broken output stream
/// (no exit code: it may still run) or a failed inspect leave it uncertain,
/// and the backup is stopped in the container.
fn exec_ended(ran: &Result<WalgExecOutput, WalgBaseBackupError>) -> bool {
    match ran {
        Ok(output) => output.exit_code >= 0,
        Err(WalgBaseBackupError::Exec {
            operation: "create exec",
            ..
        }) => true,
        Err(_) => false,
    }
}

/// Take a WAL-G base backup of a cluster from the member `request` names, in
/// its container on `docker` (see the module documentation).
pub async fn cluster_walg_base_backup(
    docker: &Docker,
    request: ClusterWalgBaseBackup,
    cancel: &CancellationToken,
) -> Result<WalgBaseBackupOutcome, WalgBaseBackupError> {
    let ClusterWalgBaseBackup {
        service_id,
        service,
        container_name,
        pg_port,
        login,
        s3,
        backup_uuid,
    } = request;
    // Cancelled before it started (the agent remembers a cancel that
    // overtook its start request): nothing may start in the container.
    if cancel.is_cancelled() {
        return Err(WalgBaseBackupError::Cancelled {
            container: container_name,
        });
    }
    refuse_overlapping_backup_push(
        docker,
        service_id,
        &container_name,
        "PostgreSQL cluster",
        cancel,
    )
    .await?;

    let prefix = walg_prefix(&s3.bucket_name, &s3.bucket_path, &service);
    let endpoint = s3
        .resolve_endpoint_for_container(docker, &container_name)
        .await;
    require_store_reachable(
        docker,
        service_id,
        &container_name,
        endpoint.as_deref(),
        &s3.region,
        cancel,
    )
    .await?;
    let env = cluster_backup_push_env(&prefix, &s3, &login, pg_port, &backup_uuid, endpoint);
    info!(
        service_id,
        service = %service,
        container = %container_name,
        pg_port,
        prefix = %prefix,
        "Running a self-contained WAL-G base backup on the cluster's primary"
    );
    // Stops the backup in the container if this future is dropped before
    // it returns (the caller's own cancel or deadline won the race).
    let stop_on_drop = StopOnDrop {
        stop: Some((
            docker.clone(),
            service_id,
            container_name.clone(),
            backup_uuid.clone(),
        )),
    };
    // WAL-G (its `wal-push` above all) writes into the data directory, so it
    // runs as the server's user; what an earlier run as root left there is
    // given back first, or `wal-push` could not write and pg_auto_failover
    // could not replace the directory on a rejoin (F-ha-21).
    let repaired =
        repair_pgdata_ownership(docker, &container_name, Some(CLUSTER_PGDATA), cancel).await?;
    if repaired > 0 {
        warn!(
            service_id,
            container = %container_name,
            repaired,
            "Gave back to the postgres user data-directory entries an earlier WAL-G run left \
             owned by root"
        );
    }
    let ran = run_walg_exec_as(
        docker,
        &container_name,
        Some(POSTGRES_OS_USER),
        CLUSTER_BACKUP_SCRIPT,
        &env,
        cancel,
    )
    .await;
    if exec_ended(&ran) {
        stop_on_drop.disarm();
    } else {
        stop_on_drop.stop_now().await;
    }
    let output = ran?;
    if output.exit_code != 0 {
        let or_empty = |text: &str| match text.trim() {
            "" => "<empty>".to_string(),
            text => text.to_string(),
        };
        return Err(WalgBaseBackupError::BackupPush {
            service_id,
            container: container_name,
            exit_code: output.exit_code,
            stderr: or_empty(&output.stderr),
            stdout: or_empty(&output.stdout),
        });
    }
    if !output.stderr.trim().is_empty() {
        info!(
            service_id,
            container = %container_name,
            "wal-g (cluster) stderr (warnings): {}",
            output.stderr.trim()
        );
    }
    match pushed_wal_range(&output.stdout) {
        Some((first, last, segments)) => info!(
            service_id,
            container = %container_name,
            %first,
            %last,
            segments,
            "Pushed the WAL the cluster base backup needs to be restored"
        ),
        None => warn!(
            service_id,
            container = %container_name,
            "The cluster base backup did not report the WAL it pushed; the control plane checks \
             the repository for it"
        ),
    }
    let lsn = match current_wal_lsn(docker, &container_name, &login, Some(pg_port)).await {
        Ok(lsn) => Some(lsn),
        Err(error) => {
            warn!(service_id, %error, "Could not read the WAL LSN after a cluster WAL-G base backup");
            None
        }
    };
    Ok(WalgBaseBackupOutcome {
        restarted: false,
        stdout: output.stdout,
        stderr: output.stderr,
        lsn,
    })
}

/// The member a node is asked to back up, or why it refuses: a request names
/// a member by ordinal, never a container, and a port PostgreSQL can listen
/// on.
fn node_cluster_target(request: &PostgresClusterWalgBackupRequest) -> Result<String, String> {
    let PostgresClusterWalgBackupRequest {
        service_id,
        service,
        ordinal,
        pg_port,
        ..
    } = request;
    if service.trim().is_empty() {
        return Err(format!(
            "the cluster backup request for service {service_id} names no service"
        ));
    }
    if *ordinal < 1 {
        return Err(format!(
            "cluster service {service_id} ('{service}') has no data member with ordinal \
             {ordinal}; data members are numbered from 1"
        ));
    }
    if !(1..=65535).contains(pg_port) {
        return Err(format!(
            "port {pg_port} of member {ordinal} of cluster service {service_id} ('{service}') \
             is not a TCP port"
        ));
    }
    Ok(super::naming::postgres_cluster_member_container_name(
        service, *ordinal,
    ))
}

/// The agent's side of `POST /agent/services/postgres/cluster-walg-backup`:
/// the request as [`cluster_walg_base_backup`] takes it, run against this
/// node's Docker.
pub async fn cluster_walg_base_backup_on_node(
    request: PostgresClusterWalgBackupRequest,
    docker: Arc<Docker>,
    cancel: CancellationToken,
) -> PostgresWalgBackupResult {
    let container_name = match node_cluster_target(&request) {
        Ok(container_name) => container_name,
        Err(reason) => return PostgresWalgBackupResult::Refused { reason },
    };
    let PostgresClusterWalgBackupRequest {
        service_id,
        service,
        ordinal: _,
        pg_port,
        username,
        password,
        database,
        destination,
        bucket_path,
        backup_uuid,
    } = request;
    match cluster_walg_base_backup(
        &docker,
        ClusterWalgBaseBackup {
            service_id,
            service,
            container_name,
            pg_port,
            login: PostgresLogin {
                username,
                password,
                database,
            },
            s3: node_s3(destination, bucket_path),
            backup_uuid,
        },
        &cancel,
    )
    .await
    {
        Ok(outcome) => PostgresWalgBackupResult::Completed {
            restarted: outcome.restarted,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            lsn: outcome.lsn,
        },
        Err(error) if error.is_refusal() => PostgresWalgBackupResult::Refused {
            reason: error.to_string(),
        },
        Err(error) => PostgresWalgBackupResult::Failed {
            reason: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_service_protocol::WorkerS3Destination;

    fn request() -> PostgresClusterWalgBackupRequest {
        PostgresClusterWalgBackupRequest {
            service_id: 4,
            service: "orders-ha".to_string(),
            ordinal: 2,
            pg_port: 6012,
            username: "app".to_string(),
            password: "p'w".to_string(),
            database: "appdb".to_string(),
            destination: WorkerS3Destination {
                bucket: "backups".to_string(),
                region: "us-east-1".to_string(),
                endpoint: Some("s3.example.test".to_string()),
                force_path_style: true,
                access_key_id: "AKID".to_string(),
                secret_access_key: "SECRET".to_string(),
                session_token: None,
            },
            bucket_path: "base".to_string(),
            backup_uuid: "uuid-1".to_string(),
        }
    }

    /// The reported failure: a broken output stream ends the read with no
    /// exit code while the script may still upload and hold its slot, and
    /// the stop was disarmed. Only an exec known to have ended disarms it.
    #[test]
    fn only_an_exec_known_to_have_ended_leaves_the_backup_unstopped() {
        let exited = |exit_code| {
            Ok(WalgExecOutput {
                exit_code,
                stdout: String::new(),
                stderr: String::new(),
            })
        };
        let exec_error = |operation| {
            Err(WalgBaseBackupError::Exec {
                container: "postgres-orders-ha-1".to_string(),
                operation,
                reason: "connection reset".to_string(),
            })
        };
        assert!(exec_ended(&exited(0)));
        assert!(exec_ended(&exited(73)));
        assert!(exec_ended(&exec_error("create exec")));
        // No exit code: the stream broke and the script may still run.
        assert!(!exec_ended(&exited(-1)));
        assert!(!exec_ended(&exec_error("start exec")));
        assert!(!exec_ended(&exec_error("inspect exec")));
        assert!(!exec_ended(&Err(WalgBaseBackupError::Cancelled {
            container: "postgres-orders-ha-1".to_string(),
        })));
    }

    /// A backup cancelled before it started touches nothing: no Docker call
    /// is made (this client has no daemon behind it).
    #[tokio::test]
    async fn a_backup_cancelled_before_it_starts_runs_nothing() {
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:1",
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client needs no daemon to be built");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let request = request();
        let backup = ClusterWalgBaseBackup {
            service_id: request.service_id,
            service: request.service,
            container_name: "postgres-orders-ha-1".to_string(),
            pg_port: request.pg_port,
            login: PostgresLogin {
                username: request.username,
                password: request.password,
                database: request.database,
            },
            s3: node_s3(request.destination, request.bucket_path),
            backup_uuid: request.backup_uuid,
        };
        let ended = cluster_walg_base_backup(&docker, backup, &cancel).await;
        assert!(
            matches!(&ended, Err(WalgBaseBackupError::Cancelled { container })
                if container == "postgres-orders-ha-1"),
            "{:?}",
            ended.map(|outcome| outcome.stdout)
        );
    }

    /// The node backs up the member the request names by ordinal, in the
    /// container the cluster engine created for it.
    #[test]
    fn the_node_targets_the_members_own_container() {
        assert_eq!(
            node_cluster_target(&request()).as_deref(),
            Ok("postgres-orders-ha-2")
        );
    }

    #[test]
    fn the_node_refuses_a_request_that_names_no_member() {
        let mut no_service = request();
        no_service.service = " ".to_string();
        let mut monitor = request();
        monitor.ordinal = 0;
        let mut port = request();
        port.pg_port = 70000;
        for (request, expected) in [
            (no_service, "names no service"),
            (monitor, "no data member with ordinal 0"),
            (port, "port 70000"),
        ] {
            let Err(reason) = node_cluster_target(&request) else {
                panic!("{request:?} must be refused");
            };
            assert!(reason.contains(expected), "{reason}");
        }
    }

    /// A refusal is answered before the node's Docker is touched.
    #[tokio::test]
    async fn a_refused_request_never_reaches_docker() {
        let docker = Arc::new(
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .expect("an HTTP Docker client is built without connecting"),
        );
        let mut monitor = request();
        monitor.ordinal = 0;
        let result =
            cluster_walg_base_backup_on_node(monitor, docker, CancellationToken::new()).await;
        assert!(
            matches!(result, PostgresWalgBackupResult::Refused { .. }),
            "{result:?}"
        );
    }

    /// The exact environment the cluster engine always ran `backup-push`
    /// with: the member's own port and pg_autoctl's data directory.
    #[test]
    fn backup_push_runs_against_the_members_port_and_data_directory() {
        let login = PostgresLogin {
            username: "app".to_string(),
            password: "p'w".to_string(),
            database: "appdb".to_string(),
        };
        let s3 = node_s3(request().destination, "base".to_string());
        let env = cluster_backup_push_env(
            "s3://backups/base/external_services/postgres/orders-ha/walg",
            &s3,
            &login,
            6012,
            "uuid-1",
            None,
        );
        assert!(env.contains(&"PGPORT=6012".to_string()), "{env:?}");
        assert!(!env.contains(&"PGPORT=5432".to_string()), "{env:?}");
        assert!(env.contains(&"PGDATA=/var/lib/postgresql/pgdata".to_string()));
        assert!(env.contains(&"PGUSER=app".to_string()));
        assert!(env.contains(&"PGPASSWORD=p'w".to_string()));
        assert!(env.contains(&"AWS_ACCESS_KEY_ID=AKID".to_string()));
        assert!(env.contains(&"AWS_S3_FORCE_PATH_STYLE=true".to_string()));
        assert!(env.contains(&"WALG_DELTA_MAX_STEPS=0".to_string()));
        assert!(env.contains(&"TEMPS_BACKUP_SLOT=temps_backup_uuid1".to_string()));
        assert!(env.contains(&"TEMPS_BACKUP_PIDFILE=/tmp/temps-walg-backup-uuid1.pid".to_string()));
    }

    /// The slot and pid file names come from the backup's id, restricted to
    /// what a slot name and a path allow, so no id can inject into the SQL
    /// or the shell the script runs.
    #[test]
    fn the_slot_and_pid_file_are_named_after_the_backup_safely() {
        let uuid = "6F1C2A90-1b2c-4d5e-8f90-0a1b2c3d4e5f";
        assert_eq!(
            backup_slot_name(uuid),
            "temps_backup_6f1c2a901b2c4d5e8f900a1b2c3d4e5f"
        );
        assert_eq!(
            backup_pidfile(uuid),
            "/tmp/temps-walg-backup-6f1c2a901b2c4d5e8f900a1b2c3d4e5f.pid"
        );
        assert_eq!(
            backup_slot_name("x'); DROP TABLE t; --"),
            "temps_backup_xdroptablet"
        );
        assert_eq!(backup_slot_name("$(reboot)"), "temps_backup_reboot");
        assert_eq!(backup_slot_name("--"), "temps_backup_unnamed");
        // A slot name is at most 63 characters.
        assert!(backup_slot_name(&"a".repeat(200)).len() <= 63);
    }

    #[test]
    fn the_pushed_wal_range_is_read_from_the_scripts_output() {
        let stdout = "INFO: Wrote backup with name base_000000010000000000000004\n\
                      temps-wal-range: 000000010000000000000002 000000010000000000000004 3\n";
        assert_eq!(
            pushed_wal_range(stdout),
            Some((
                "000000010000000000000002".to_string(),
                "000000010000000000000004".to_string(),
                3
            ))
        );
        assert_eq!(
            pushed_wal_range("INFO: Wrote backup with name base_x"),
            None
        );
        assert_eq!(pushed_wal_range("temps-wal-range: a b many"), None);
    }

    /// The request's password never reaches a log line.
    #[test]
    fn the_requests_debug_hides_the_password_and_secret_key() {
        let printed = format!("{:?}", request());
        assert!(!printed.contains("p'w"), "{printed}");
        assert!(!printed.contains("SECRET"), "{printed}");
        assert!(printed.contains("orders-ha"), "{printed}");
    }
}

/// The cluster backup against the real cluster image and a real S3 store
/// (RustFS), with the member running as pg_auto_failover runs it: archiving
/// off. Skips without Docker, or when an image is neither present nor
/// pullable.
#[cfg(test)]
#[cfg(feature = "docker-tests")]
mod docker_tests {
    use super::*;
    use bollard::models::{ContainerCreateBody, HostConfig, NetworkCreateRequest, PortBinding};
    use bollard::query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
        RemoveContainerOptionsBuilder, StartContainerOptions,
    };
    use futures::{FutureExt, StreamExt};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    const CLUSTER_IMAGE: &str = crate::externalsvc::postgres_cluster::DEFAULT_CLUSTER_IMAGE;
    const RUSTFS_IMAGE: &str = "rustfs/rustfs:1.0.0";
    const S3_KEY: &str = "rustfsadmin";
    const BUCKET: &str = "backups";
    const SERVICE: &str = "orders-ha";
    const PG_PORT: i32 = 6012;
    const PG_BIN: &str = "/usr/lib/postgresql/18/bin";

    /// Everything one test created, removed by [`Fixture::remove`].
    struct Fixture {
        docker: Docker,
        prefix: String,
        containers: std::sync::Mutex<Vec<String>>,
        network: String,
    }

    impl Fixture {
        /// Run the test's `body`, then remove what it created, whether it
        /// returned an error, failed an assertion or passed.
        async fn finish(&self, body: impl std::future::Future<Output = Result<(), String>>) {
            let outcome = std::panic::AssertUnwindSafe(body).catch_unwind().await;
            self.remove().await;
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => panic!("{error}"),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }

        async fn remove(&self) {
            let containers = self
                .containers
                .lock()
                .map(|names| names.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
            for name in &containers {
                let _ = self
                    .docker
                    .remove_container(
                        name,
                        Some(
                            RemoveContainerOptionsBuilder::new()
                                .force(true)
                                .v(true)
                                .build(),
                        ),
                    )
                    .await;
            }
            let _ = self.docker.remove_network(&self.network).await;
        }

        /// A container on the test's network, started.
        async fn start(&self, suffix: &str, body: ContainerCreateBody) -> Result<String, String> {
            let name = format!("{}-{suffix}", self.prefix);
            self.docker
                .create_container(
                    Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                    ContainerCreateBody {
                        host_config: Some(HostConfig {
                            network_mode: Some(self.network.clone()),
                            ..body.host_config.clone().unwrap_or_default()
                        }),
                        ..body
                    },
                )
                .await
                .map_err(|error| format!("create {name}: {error}"))?;
            self.containers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(name.clone());
            self.docker
                .start_container(&name, None::<StartContainerOptions>)
                .await
                .map_err(|error| format!("start {name}: {error}"))?;
            Ok(name)
        }
    }

    /// Pull `image` only when it is missing: an image already on the host
    /// is never replaced.
    async fn have_image(docker: &Docker, image: &str) -> bool {
        if docker.inspect_image(image).await.is_ok() {
            return true;
        }
        let mut pull = docker.create_image(
            Some(CreateImageOptionsBuilder::new().from_image(image).build()),
            None,
            None,
        );
        while let Some(item) = pull.next().await {
            if let Err(error) = item {
                eprintln!("could not pull {image}, skipping: {error}");
                return false;
            }
        }
        true
    }

    async fn fixture() -> Option<Fixture> {
        let docker = Docker::connect_with_local_defaults().ok()?;
        if docker.ping().await.is_err() {
            eprintln!("Docker unavailable, skipping");
            return None;
        }
        if !have_image(&docker, CLUSTER_IMAGE).await || !have_image(&docker, RUSTFS_IMAGE).await {
            return None;
        }
        let prefix = format!("temps-test-cluster-walg-{}", uuid::Uuid::new_v4().simple());
        let network = format!("{prefix}-net");
        docker
            .create_network(NetworkCreateRequest {
                name: network.clone(),
                ..Default::default()
            })
            .await
            .expect("create the test network");
        Some(Fixture {
            docker,
            prefix,
            containers: std::sync::Mutex::new(Vec::new()),
            network,
        })
    }

    /// RustFS with a `backups` bucket; returns its name on the network.
    async fn start_store(fixture: &Fixture) -> Result<String, String> {
        let name = fixture
            .start(
                "s3",
                ContainerCreateBody {
                    image: Some(RUSTFS_IMAGE.to_string()),
                    env: Some(vec![
                        format!("RUSTFS_ACCESS_KEY={S3_KEY}"),
                        format!("RUSTFS_SECRET_KEY={S3_KEY}"),
                    ]),
                    host_config: Some(HostConfig {
                        port_bindings: Some(HashMap::from([(
                            "9000/tcp".to_string(),
                            Some(vec![PortBinding {
                                host_ip: Some("127.0.0.1".to_string()),
                                host_port: Some(String::new()),
                            }]),
                        )])),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        let port: u16 = fixture
            .docker
            .inspect_container(&name, None::<InspectContainerOptions>)
            .await
            .map_err(|error| error.to_string())?
            .network_settings
            .and_then(|settings| settings.ports)
            .and_then(|ports| ports.get("9000/tcp").cloned().flatten())
            .and_then(|bindings| bindings.first().and_then(|b| b.host_port.clone()))
            .and_then(|port| port.parse().ok())
            .ok_or("RustFS has no published port")?;
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .region(aws_sdk_s3::config::Region::new("us-east-1"))
                .endpoint_url(format!("http://127.0.0.1:{port}"))
                .credentials_provider(aws_sdk_s3::config::Credentials::new(
                    S3_KEY,
                    S3_KEY,
                    None,
                    None,
                    "cluster-walg-test",
                ))
                .force_path_style(true)
                .build(),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match client.create_bucket().bucket(BUCKET).send().await {
                Ok(_) => return Ok(name),
                Err(error) if Instant::now() > deadline => {
                    return Err(format!("RustFS never accepted the bucket: {error:?}"))
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    }

    fn credentials(store: &str) -> S3Credentials {
        S3Credentials {
            access_key_id: S3_KEY.to_string(),
            secret_key: S3_KEY.to_string(),
            session_token: None,
            region: "us-east-1".to_string(),
            endpoint: Some(format!("http://{store}:9000")),
            bucket_name: BUCKET.to_string(),
            bucket_path: "base".to_string(),
            force_path_style: true,
        }
    }

    fn login() -> PostgresLogin {
        PostgresLogin {
            username: "app".to_string(),
            password: String::new(),
            database: "postgres".to_string(),
        }
    }

    /// A cluster data member as pg_auto_failover runs it: its own port, the
    /// members' data directory, `archive_mode` off. `path_prefix` goes in
    /// front of the image's `PATH`.
    async fn start_member(fixture: &Fixture, path_prefix: Option<&str>) -> Result<String, String> {
        let image_path = fixture
            .docker
            .inspect_image(CLUSTER_IMAGE)
            .await
            .map_err(|error| error.to_string())?
            .config
            .and_then(|config| config.env)
            .unwrap_or_default()
            .into_iter()
            .find_map(|line| line.strip_prefix("PATH=").map(str::to_string))
            .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".to_string());
        let path = match path_prefix {
            Some(prefix) => format!("{prefix}:{PG_BIN}:{image_path}"),
            None => format!("{PG_BIN}:{image_path}"),
        };
        let name = fixture
            .start(
                "member",
                ContainerCreateBody {
                    image: Some(CLUSTER_IMAGE.to_string()),
                    user: Some("postgres".to_string()),
                    env: Some(vec![format!("PATH={path}")]),
                    entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
                    cmd: Some(vec![format!(
                        "initdb -D {CLUSTER_PGDATA} -U app --auth=trust >/dev/null && \
                         exec postgres -D {CLUSTER_PGDATA} -p {PG_PORT} \
                         -c listen_addresses=localhost -c archive_mode=off -c wal_level=replica"
                    )]),
                    ..Default::default()
                },
            )
            .await?;
        sql(&fixture.docker, &name, "SELECT 1", Duration::from_secs(60)).await?;
        Ok(name)
    }

    /// Run `query` in `container` until it answers or `wait` passes.
    async fn sql(
        docker: &Docker,
        container: &str,
        query: &str,
        wait: Duration,
    ) -> Result<String, String> {
        let deadline = Instant::now() + wait;
        loop {
            let output = run_walg_exec(
                docker,
                container,
                &format!("psql -X -At -h localhost -p {PG_PORT} -U app -d postgres -c \"$Q\""),
                &[format!("Q={query}")],
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
            if output.exit_code == 0 {
                return Ok(output.stdout.trim().to_string());
            }
            if Instant::now() > deadline {
                return Err(format!("{query}: {}{}", output.stdout, output.stderr));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn shell(
        docker: &Docker,
        container: &str,
        script: &str,
    ) -> Result<(i64, String), String> {
        let output = run_walg_exec(docker, container, script, &[], &CancellationToken::new())
            .await
            .map_err(|error| error.to_string())?;
        Ok((
            output.exit_code,
            format!("{}{}", output.stdout, output.stderr),
        ))
    }

    fn backup(member: &str, store: &str, backup_uuid: &str) -> ClusterWalgBaseBackup {
        ClusterWalgBaseBackup {
            service_id: 4,
            service: SERVICE.to_string(),
            container_name: member.to_string(),
            pg_port: PG_PORT,
            login: login(),
            s3: credentials(store),
            backup_uuid: backup_uuid.to_string(),
        }
    }

    /// The reported failure: a cluster member runs with archiving off, so a
    /// bare `backup-push` restored to "could not locate required checkpoint
    /// record". The backup now carries its WAL: a fresh container restores
    /// it, and every row is back. Nothing is left on the member: no slot,
    /// no pid file.
    #[tokio::test]
    async fn a_cluster_backup_restores_into_a_fresh_container() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let body = async {
            let store = start_store(&fixture).await?;
            let member = start_member(&fixture, None).await?;
            let docker = fixture.docker.clone();
            sql(
                &docker,
                &member,
                "CREATE TABLE t (i int); INSERT INTO t SELECT generate_series(1, 3000)",
                Duration::from_secs(10),
            )
            .await?;
            assert_eq!(
                sql(&docker, &member, "SHOW archive_mode", Duration::ZERO).await?,
                "off"
            );

            let backup_uuid = uuid::Uuid::new_v4().to_string();
            let outcome = cluster_walg_base_backup(
                &docker,
                backup(&member, &store, &backup_uuid),
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| format!("the backup failed: {error}"))?;
            let (_first, _last, segments) = pushed_wal_range(&outcome.stdout)
                .ok_or_else(|| format!("no WAL range in {:?}", outcome.stdout))?;
            assert!(segments >= 1, "{:?}", outcome.stdout);
            assert_eq!(
                sql(
                    &docker,
                    &member,
                    "SELECT count(*) FROM pg_replication_slots",
                    Duration::ZERO
                )
                .await?,
                "0",
                "the backup's temporary slot outlived it"
            );
            let (pidfile_left, _) = shell(
                &docker,
                &member,
                &format!("test -e {}", backup_pidfile(&backup_uuid)),
            )
            .await?;
            assert_ne!(pidfile_left, 0, "the backup's pid file outlived it");

            // Restore into a container of its own, as a restore does.
            let prefix = walg_prefix(BUCKET, "base", SERVICE);
            let restore = fixture
                .start(
                    "restore",
                    ContainerCreateBody {
                        image: Some(CLUSTER_IMAGE.to_string()),
                        user: Some("postgres".to_string()),
                        env: Some(vec![
                            format!("WALG_S3_PREFIX={prefix}"),
                            format!("AWS_ACCESS_KEY_ID={S3_KEY}"),
                            format!("AWS_SECRET_ACCESS_KEY={S3_KEY}"),
                            "AWS_REGION=us-east-1".to_string(),
                            format!("AWS_ENDPOINT=http://{store}:9000"),
                            "AWS_S3_FORCE_PATH_STYLE=true".to_string(),
                        ]),
                        entrypoint: Some(vec!["sleep".to_string()]),
                        cmd: Some(vec!["600".to_string()]),
                        ..Default::default()
                    },
                )
                .await?;
            let (code, output) = shell(
                &docker,
                &restore,
                &format!(
                    "set -e; export PATH={PG_BIN}:$PATH; D={CLUSTER_PGDATA}; \
                     mkdir -p $D; chmod 700 $D; \
                     wal-g backup-fetch $D LATEST; touch $D/recovery.signal; \
                     printf \"restore_command = 'wal-g wal-fetch %%f %%p'\\n\" >> $D/postgresql.auto.conf; \
                     pg_ctl -D $D -o '-p {PG_PORT} -c listen_addresses=localhost' -l /tmp/pg.log -w -t 120 start \
                     || {{ cat /tmp/pg.log; exit 1; }}"
                ),
            )
            .await?;
            assert_eq!(code, 0, "the restore did not start: {output}");
            assert_eq!(
                sql(
                    &docker,
                    &restore,
                    "SELECT count(*) FROM t",
                    Duration::from_secs(60)
                )
                .await?,
                "3000"
            );
            Ok::<(), String>(())
        };
        fixture.finish(body).await;
    }

    /// Every entry of the member's data directory the postgres user does
    /// not own, listed as root.
    async fn foreign_entries(docker: &Docker, member: &str) -> Result<String, String> {
        let output = run_walg_exec_as(
            docker,
            member,
            Some("root"),
            &format!("find {CLUSTER_PGDATA} -xdev ! -user postgres"),
            &[],
            &CancellationToken::new(),
        )
        .await
        .map_err(|error| error.to_string())?;
        if output.exit_code != 0 {
            return Err(format!("listing failed: {}", output.stderr));
        }
        Ok(output.stdout.trim().to_string())
    }

    /// F-ha-21: WAL-G run as root left `pg_wal/walg_data/walg_archive_status`
    /// owned by root in a member's data directory, which pg_auto_failover
    /// could then not remove when it rejoined the member as a standby: the
    /// member lost its data directory and never came back. A cluster backup
    /// now leaves nothing there the postgres user does not own, and gives
    /// back what an earlier run as root left, so its own `wal-push` (as
    /// postgres) can still write there.
    #[tokio::test]
    async fn a_cluster_backup_leaves_the_data_directory_to_the_postgres_user() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let body = async {
            let store = start_store(&fixture).await?;
            let member = start_member(&fixture, None).await?;
            let docker = fixture.docker.clone();
            sql(
                &docker,
                &member,
                "CREATE TABLE t (i int); INSERT INTO t SELECT generate_series(1, 100)",
                Duration::from_secs(10),
            )
            .await?;

            let first = uuid::Uuid::new_v4().to_string();
            cluster_walg_base_backup(
                &docker,
                backup(&member, &store, &first),
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| format!("the first backup failed: {error}"))?;
            let status_dir = format!("{CLUSTER_PGDATA}/pg_wal/walg_data/walg_archive_status");
            let (code, _) = shell(&docker, &member, &format!("test -d {status_dir}")).await?;
            assert_eq!(
                code, 0,
                "the backup's wal-push kept no status in the data directory"
            );
            assert_eq!(foreign_entries(&docker, &member).await?, "");

            // What a backup run by an earlier release, as root, left.
            let left = run_walg_exec_as(
                &docker,
                &member,
                Some("root"),
                &format!(
                    "rm -rf {CLUSTER_PGDATA}/pg_wal/walg_data && mkdir -p {status_dir} && \
                     touch {status_dir}/000000010000000000000001.done"
                ),
                &[],
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
            assert_eq!(left.exit_code, 0, "{}", left.stderr);
            assert_ne!(foreign_entries(&docker, &member).await?, "");

            let second = uuid::Uuid::new_v4().to_string();
            cluster_walg_base_backup(
                &docker,
                backup(&member, &store, &second),
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| format!("the second backup failed: {error}"))?;
            assert_eq!(
                foreign_entries(&docker, &member).await?,
                "",
                "the backup left root-owned entries in the data directory"
            );
            Ok::<(), String>(())
        };
        fixture.finish(body).await;
    }

    /// How a test ends a running backup.
    #[derive(Clone, Copy, Debug)]
    enum Ending {
        /// Its cancellation token fires.
        Cancel,
        /// Its future is dropped, as the executor drops an engine whose
        /// cancel or deadline won the race.
        Drop,
    }

    /// Run a backup whose `wal-g backup-push` uploads until stopped (and,
    /// with `ignores_term`, ignores `TERM`), end it with `ending`, and check
    /// that nothing of it is left in the member's container: no WAL-G, no
    /// slot, no pid file.
    async fn a_backup_ended_by(ending: Ending, ignores_term: bool) {
        let Some(fixture) = fixture().await else {
            return;
        };
        let body = async {
            let store = start_store(&fixture).await?;
            let member = start_member(&fixture, Some("/tmp/fakebin")).await?;
            let docker = fixture.docker.clone();
            let on_term = if ignores_term {
                r#"trap '' TERM"#
            } else {
                r#"trap 'kill \$s; wait \$s; exit 143' TERM"#
            };
            let (code, output) = shell(
                &docker,
                &member,
                &format!(
                    r#"set -e
mkdir -p /tmp/fakebin
real=$(PATH=${{PATH#/tmp/fakebin:}}; command -v wal-g)
cat > /tmp/fakebin/wal-g <<SCRIPT
#!/bin/sh
if [ "\$1" = backup-push ]; then
  {on_term}
  sleep 600 & s=\$!
  wait \$s
  exit 143
fi
exec $real "\$@"
SCRIPT
chmod +x /tmp/fakebin/wal-g"#
                ),
            )
            .await?;
            assert_eq!(code, 0, "{output}");

            let backup_uuid = uuid::Uuid::new_v4().to_string();
            let cancel = CancellationToken::new();
            let running = tokio::spawn({
                let docker = docker.clone();
                let request = backup(&member, &store, &backup_uuid);
                let cancel = cancel.clone();
                async move { cluster_walg_base_backup(&docker, request, &cancel).await }
            });
            let probe = || async {
                super::super::postgres_walg_backup::probe_backup_push(
                    &docker,
                    &member,
                    &CancellationToken::new(),
                )
                .await
                .map_err(|error| error.to_string())
            };
            let slots = || {
                sql(
                    &docker,
                    &member,
                    "SELECT count(*) FROM pg_replication_slots",
                    Duration::ZERO,
                )
            };
            // Wait until the slot is held and the upload runs.
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let (probe, slots) = (probe().await?, slots().await?);
                if probe == super::super::postgres_walg_backup::BackupPushProbe::Running
                    && slots == "1"
                {
                    break;
                }
                if Instant::now() > deadline || running.is_finished() {
                    return Err(format!(
                        "the backup never started uploading (slots: {slots})"
                    ));
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }

            match ending {
                Ending::Cancel => {
                    cancel.cancel();
                    let ended = tokio::time::timeout(Duration::from_secs(60), running)
                        .await
                        .map_err(|_| "the cancelled backup did not return".to_string())?
                        .map_err(|error| error.to_string())?;
                    assert!(
                        matches!(ended, Err(WalgBaseBackupError::Cancelled { .. })),
                        "{:?}",
                        ended.map(|outcome| outcome.stdout)
                    );
                }
                Ending::Drop => running.abort(),
            }
            // Dropped, the stop runs on its own task: wait for it, bounded.
            let deadline = Instant::now() + STOP_EXEC_TIMEOUT + Duration::from_secs(5);
            loop {
                let (probe, slots) = (probe().await?, slots().await?);
                let (pidfile_left, _) = shell(
                    &docker,
                    &member,
                    &format!("test -e {}", backup_pidfile(&backup_uuid)),
                )
                .await?;
                if probe == super::super::postgres_walg_backup::BackupPushProbe::Idle
                    && slots == "0"
                    && pidfile_left != 0
                {
                    return Ok(());
                }
                if Instant::now() > deadline {
                    return Err(format!(
                        "after {ending:?} the backup is still there: WAL-G {probe:?}, slots \
                         {slots}, pid file left: {}",
                        pidfile_left == 0
                    ));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        fixture.finish(body).await;
    }

    /// The reported failure: cancelling a backup left WAL-G uploading in
    /// the member's container, and the node's backup slot stayed taken until
    /// it ended. Cancelling now stops it there, closes the session that holds
    /// the temporary slot, and removes the pid file.
    #[tokio::test]
    async fn a_cancelled_cluster_backup_stops_in_the_members_container() {
        a_backup_ended_by(Ending::Cancel, false).await;
    }

    /// A WAL-G that ignores `TERM` is killed, and the slot is dropped even
    /// so: WAL-G never holds the session's input.
    #[tokio::test]
    async fn a_cancelled_backup_whose_walg_ignores_term_is_still_stopped() {
        a_backup_ended_by(Ending::Cancel, true).await;
    }

    /// The executor drops the engine's future when its cancel or deadline
    /// wins the race; the backup is stopped in the container all the same.
    #[tokio::test]
    async fn a_dropped_cluster_backup_is_stopped_in_the_members_container() {
        a_backup_ended_by(Ending::Drop, false).await;
    }
}
