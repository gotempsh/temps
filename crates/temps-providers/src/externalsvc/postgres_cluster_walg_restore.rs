// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Docker half of an in-place restore of a PostgreSQL HA cluster
//! (pg_auto_failover), everything that runs in helper containers or in a
//! member's container. The control plane orders the steps
//! (`ExternalServiceManager::restore_postgres_cluster`):
//!
//! 1. [`stage_cluster_backup`] fetches the backup into a scratch volume and
//!    proves it can be started: PostgreSQL recovers it with the WAL the
//!    backup pushed and promotes, in the helper, before any member is
//!    touched. A backup that cannot be started (no WAL, a store that cannot
//!    be reached) fails here, and the cluster keeps running untouched. The
//!    staged files are a cleanly stopped primary, and their system
//!    identifier is recorded.
//! 2. The control plane tears the cluster down (the only destructive step,
//!    which requires the [`StagedClusterBackup`] of step 1).
//! 3. [`seed_member_volume`] copies the staged data directory into the data
//!    volume of the member that must become primary.
//! 4. The control plane rebuilds the cluster with that member registered
//!    first, and verifies with [`member_system_identifier`] that the primary
//!    serves the staged data (an empty member that registered first would
//!    have initialised a new system identifier).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use bollard::models::{ContainerCreateBody, HostConfig, VolumeCreateRequest};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, InspectContainerOptions, LogsOptions, RemoveContainerOptions,
    RemoveVolumeOptions, StartContainerOptions, WaitContainerOptions,
};
use bollard::Docker;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::postgres_cluster_walg_backup::CLUSTER_PGDATA;
use super::postgres_walg_backup::{run_walg_exec_as, POSTGRES_OS_USER};

/// The script [`stage_cluster_backup`] runs: see its own header.
pub const CLUSTER_STAGE_SCRIPT: &str = include_str!("postgres_cluster_walg_restore.sh");

/// The line [`CLUSTER_STAGE_SCRIPT`] ends with once the backup is staged:
/// `temps-restore-staged: <system identifier> <databases, comma-separated>`.
pub const STAGED_MARKER: &str = "temps-restore-staged: ";

/// The line the helper scripts print before each step.
const STEP_MARKER: &str = "temps-restore-step: ";

/// The line [`SEED_SCRIPT`] ends with once the member's volume holds the
/// staged data directory.
const SEEDED_MARKER: &str = "temps-restore-seeded";

/// Copies the staged data directory (`/stage/pgdata`) into a member's data
/// volume (`/var/lib/postgresql`), refusing one that already holds a data
/// directory: that would be a member this restore did not just create.
const SEED_SCRIPT: &str = r#"set -eu
echo "temps-restore-step: seed"
[ -f /stage/pgdata/PG_VERSION ] || { echo "temps-restore-error: the staging volume holds no data directory" >&2; exit 64; }
if [ -e /var/lib/postgresql/pgdata ]; then
  echo "temps-restore-error: the member's volume already holds a data directory" >&2
  exit 65
fi
cp -a /stage/pgdata /var/lib/postgresql/pgdata
chown -R postgres:postgres /var/lib/postgresql
chmod 0700 /var/lib/postgresql/pgdata
echo "temps-restore-seeded""#;

/// Lines of a helper's log kept for its error.
const HELPER_LOG_TAIL_LINES: &str = "60";

/// How often a running helper is checked for cancellation and its deadline.
const HELPER_POLL: Duration = Duration::from_secs(1);

/// How long stopping a helper, reading its exit code and log, and removing
/// it may take once it ended or its deadline passed. Separate from the
/// helper's own deadline, so a slow daemon cannot hold the restore past it
/// by more than this.
const HELPER_SETTLE_BUDGET: Duration = Duration::from_secs(120);

/// Upper bound of reading a running member's system identifier.
const MEMBER_IDENTITY_TIMEOUT: Duration = Duration::from_secs(30);

/// What step 1 of the restore produced: a scratch volume holding the
/// backup as a cleanly stopped, promoted primary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedClusterBackup {
    /// The scratch volume holding `pgdata/`.
    pub volume: String,
    /// `pg_control_system().system_identifier` of the restored data.
    pub system_identifier: String,
    /// The databases the restored data serves (connectable, not templates).
    pub databases: Vec<String>,
}

/// How [`stage_cluster_backup`] picks the base backup in the repository.
#[derive(Clone, PartialEq, Eq)]
pub enum StageFetch {
    Latest,
    /// A named base backup (`base_…`).
    Snapshot(String),
    /// The base backup whose user data is this.
    UserData(String),
}

/// One staging run. No `Debug`: `env` holds the S3 secret key.
#[derive(Clone)]
pub struct ClusterRestoreStage {
    pub service_id: i32,
    /// The cluster service's name, for errors and logs.
    pub service: String,
    /// The scratch volume to create and fill. It must not exist yet.
    pub volume: String,
    /// The cluster image (WAL-G and the PostgreSQL the backup was taken with).
    pub image: String,
    /// WAL-G's settings as `NAME=value` (`WALG_S3_PREFIX`, `AWS_*`).
    pub walg_env: Vec<String>,
    pub fetch: StageFetch,
    /// Labels for the helper container, so startup reconciliation can
    /// fence an interrupted restore
    /// ([`restore_helper_labels`](crate::externalsvc::restore_helper::restore_helper_labels)).
    pub labels: HashMap<String, String>,
    /// Labels for the scratch volume, so startup reconciliation removes it
    /// when a restart cut the restore off before it could
    /// ([`restore_scratch_volume_labels`](crate::externalsvc::restore_helper::restore_scratch_volume_labels)).
    pub volume_labels: HashMap<String, String>,
    /// The helper's network (`None`: Docker's default bridge).
    pub network_mode: Option<String>,
    /// How long the whole staging (fetch and recovery) may take.
    pub deadline: Duration,
}

/// Why a step of the restore that runs in Docker failed.
#[derive(Debug, thiserror::Error)]
pub enum ClusterRestoreNodeError {
    #[error(
        "could not create the scratch volume '{volume}' for the restore of cluster service \
         {service_id} ('{service}'): {source}"
    )]
    VolumeCreate {
        service_id: i32,
        service: String,
        volume: String,
        #[source]
        source: bollard::errors::Error,
    },
    #[error(
        "could not run the restore helper '{helper}' of cluster service {service_id} \
         ('{service}'): {reason}"
    )]
    Helper {
        service_id: i32,
        service: String,
        helper: String,
        reason: String,
    },
    #[error(
        "the restore helper of cluster service {service_id} ('{service}') failed at step \
         '{step}' (exit code {exit_code}): {detail}"
    )]
    StepFailed {
        service_id: i32,
        service: String,
        step: String,
        exit_code: i64,
        detail: String,
    },
    #[error(
        "the restore helper of cluster service {service_id} ('{service}') did not finish \
         within {deadline_secs}s (last step '{step}'); it was stopped"
    )]
    TimedOut {
        service_id: i32,
        service: String,
        step: String,
        deadline_secs: u64,
    },
    #[error(
        "the restore helper '{helper}' of cluster service {service_id} ('{service}') could not \
         be confirmed stopped: {reason}. It may still be running; Temps' startup reconciliation \
         stops and removes it by its restore labels"
    )]
    NotFenced {
        service_id: i32,
        service: String,
        helper: String,
        reason: String,
    },
    #[error(
        "the restore of cluster service {service_id} ('{service}') was cancelled at step \
         '{step}'; its helper was stopped"
    )]
    Cancelled {
        service_id: i32,
        service: String,
        step: String,
    },
    #[error(
        "the restore helper of cluster service {service_id} ('{service}') ended without \
         reporting the restored system identifier: {detail}"
    )]
    NoIdentity {
        service_id: i32,
        service: String,
        detail: String,
    },
    #[error(
        "could not read the system identifier of member '{container}' of cluster service \
         {service_id} ('{service}'): {reason}"
    )]
    MemberIdentity {
        service_id: i32,
        service: String,
        container: String,
        reason: String,
    },
}

/// How a helper container ended.
struct HelperRun {
    exit_code: i64,
    logs: String,
}

enum HelperEnd {
    /// Docker reported that it exited (with any exit code).
    Exited,
    Cancelled,
    TimedOut,
    /// Docker's wait ended without reporting an exit: the helper may still
    /// be running, so it is stopped and the run fails.
    Unobserved(String),
}

/// The step a helper's output last announced.
pub fn last_step(output: &str) -> Option<&str> {
    output
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(STEP_MARKER))
        .map(str::trim)
}

/// The system identifier and databases [`CLUSTER_STAGE_SCRIPT`] reported:
/// `<system identifier> <JSON array of database names>`. `None` when the
/// identifier is not a number or the list is not a JSON array of strings.
pub fn parse_staged(output: &str) -> Option<(String, Vec<String>)> {
    let line = output
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(STAGED_MARKER))?
        .trim();
    let (sysid, databases) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if sysid.is_empty() || !sysid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let databases = databases.trim();
    let databases = if databases.is_empty() {
        Vec::new()
    } else {
        serde_json::from_str::<Vec<String>>(databases).ok()?
    };
    Some((sysid.to_string(), databases))
}

/// The environment selecting the base backup, for [`CLUSTER_STAGE_SCRIPT`].
fn fetch_env(fetch: &StageFetch) -> Vec<String> {
    match fetch {
        StageFetch::Latest => vec!["TEMPS_FETCH_MODE=latest".to_string()],
        StageFetch::Snapshot(name) => vec![
            "TEMPS_FETCH_MODE=snapshot".to_string(),
            format!("TEMPS_FETCH_SNAPSHOT={name}"),
        ],
        StageFetch::UserData(user_data) => vec![
            "TEMPS_FETCH_MODE=user-data".to_string(),
            format!("TEMPS_FETCH_USER_DATA={user_data}"),
        ],
    }
}

/// Lines of `logs` worth showing in an error: the helper's own `temps-`
/// lines and the last lines of output, bounded.
fn error_detail(logs: &str) -> String {
    let errors: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("temps-restore-error:"))
        .collect();
    let tail: Vec<&str> = logs
        .lines()
        .rev()
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut detail = errors.join("; ");
    if !tail.is_empty() {
        if !detail.is_empty() {
            detail.push_str(". ");
        }
        detail.push_str("Last output: ");
        detail.push_str(&tail.join(" | "));
    }
    if detail.is_empty() {
        "no output".to_string()
    } else {
        detail
    }
}

/// Remove `volume`, logging a failure: cleanup of what this restore created.
pub async fn remove_restore_volume(docker: &Docker, service_id: i32, volume: &str) {
    if let Err(error) = docker
        .remove_volume(volume, Some(RemoveVolumeOptions { force: true }))
        .await
    {
        if !matches!(
            error,
            bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            }
        ) {
            warn!(
                service_id,
                volume,
                error = %error,
                "Could not remove a volume the cluster restore created"
            );
        }
    }
}

/// Remove helper `name`. Already gone counts as removed.
async fn remove_helper(docker: &Docker, name: &str) -> Result<(), String> {
    match docker
        .remove_container(
            name,
            Some(RemoveContainerOptions {
                force: true,
                v: false,
                ..Default::default()
            }),
        )
        .await
    {
        Ok(())
        | Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(error) => Err(format!("removing it failed: {error}")),
    }
}

/// Why settling a helper did not finish.
enum Unsettled {
    /// It may still be running.
    Running(String),
    /// It is stopped, but its container is still there.
    Unremoved(String),
}

/// Run the helper container `name` built from `body` to its end, stopping
/// it when `is_cancelled` says so or `deadline` passes. `deadline` covers
/// creating and starting it too; stopping, reading and removing it then
/// get [`HELPER_SETTLE_BUDGET`]. The container is removed on every path
/// where Docker answers, and a helper that could not be confirmed stopped
/// is a [`ClusterRestoreNodeError::NotFenced`], never assumed stopped.
async fn run_helper(
    docker: &Docker,
    service_id: i32,
    service: &str,
    name: &str,
    body: ContainerCreateBody,
    deadline: Duration,
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(HelperEnd, HelperRun), ClusterRestoreNodeError> {
    let helper_error = |reason: String| ClusterRestoreNodeError::Helper {
        service_id,
        service: service.to_string(),
        helper: name.to_string(),
        reason,
    };
    let not_fenced = |reason: String| ClusterRestoreNodeError::NotFenced {
        service_id,
        service: service.to_string(),
        helper: name.to_string(),
        reason,
    };
    let timed_out = |step: &str| ClusterRestoreNodeError::TimedOut {
        service_id,
        service: service.to_string(),
        step: step.to_string(),
        deadline_secs: deadline.as_secs(),
    };
    let started = Instant::now();
    match tokio::time::timeout(
        deadline,
        docker.create_container(
            Some(CreateContainerOptionsBuilder::new().name(name).build()),
            body,
        ),
    )
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => return Err(helper_error(format!("create: {error}"))),
        Err(_) => {
            // The daemon may still create it: remove whatever it made.
            return Err(settle_removal(docker, name)
                .await
                .map_or_else(not_fenced, |()| timed_out("create")));
        }
    }
    let remaining = deadline.saturating_sub(started.elapsed());
    match tokio::time::timeout(
        remaining,
        docker.start_container(name, None::<StartContainerOptions>),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return Err(settle_removal(docker, name)
                .await
                .map_or_else(not_fenced, |()| helper_error(format!("start: {error}"))));
        }
        Err(_) => {
            return Err(settle_removal(docker, name)
                .await
                .map_or_else(not_fenced, |()| timed_out("start")));
        }
    }

    let end = {
        let mut waiter = docker.wait_container(name, None::<WaitContainerOptions>);
        let mut ticks = tokio::time::interval(HELPER_POLL);
        loop {
            tokio::select! {
                // bollard reports a non-zero exit as a wait error; the exit
                // code is read from the container below either way. Any other
                // end of the wait says nothing about whether it stopped.
                item = waiter.next() => match item {
                    Some(Ok(_))
                    | Some(Err(bollard::errors::Error::DockerContainerWaitError { .. })) => {
                        break HelperEnd::Exited
                    }
                    Some(Err(error)) => {
                        break HelperEnd::Unobserved(format!("waiting for it failed: {error}"))
                    }
                    None => {
                        break HelperEnd::Unobserved(
                            "Docker ended the wait without reporting an exit".to_string(),
                        )
                    }
                },
                _ = ticks.tick() => {
                    if is_cancelled() {
                        break HelperEnd::Cancelled;
                    }
                    if started.elapsed() >= deadline {
                        break HelperEnd::TimedOut;
                    }
                }
            }
        }
    };
    let settle = async {
        if !matches!(end, HelperEnd::Exited) {
            match docker
                .stop_container(
                    name,
                    Some(bollard::query_parameters::StopContainerOptions {
                        t: Some(10),
                        ..Default::default()
                    }),
                )
                .await
            {
                Ok(()) => {}
                // Already stopped, or already gone.
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 304 | 404,
                    ..
                }) => {}
                Err(error) => {
                    return Err(Unsettled::Running(format!("stopping it failed: {error}")))
                }
            }
        }
        let state = docker
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()
            .and_then(|inspected| inspected.state);
        if state.as_ref().and_then(|state| state.running) == Some(true) {
            return Err(Unsettled::Running(
                "Docker still reports it running".to_string(),
            ));
        }
        let exit_code = state.and_then(|state| state.exit_code).unwrap_or(-1);
        let logs = docker
            .logs(
                name,
                Some(LogsOptions {
                    stdout: true,
                    stderr: true,
                    tail: HELPER_LOG_TAIL_LINES.to_string(),
                    ..Default::default()
                }),
            )
            .map(|chunk| match chunk {
                Ok(chunk) => chunk.to_string(),
                Err(error) => format!("[log read error: {error}]\n"),
            })
            .collect::<Vec<_>>()
            .await
            .join("");
        remove_helper(docker, name)
            .await
            .map_err(Unsettled::Unremoved)?;
        Ok(HelperRun { exit_code, logs })
    };
    match tokio::time::timeout(HELPER_SETTLE_BUDGET, settle).await {
        // Stopped and removed, but its exit was never reported: what it did
        // is unknown, so the step fails rather than trusting its log.
        Ok(Ok(run)) => match end {
            HelperEnd::Unobserved(reason) => Err(helper_error(format!(
                "{reason}; the helper was stopped and removed, but its result is unknown"
            ))),
            end => Ok((end, run)),
        },
        Ok(Err(Unsettled::Running(reason))) => Err(not_fenced(reason)),
        // Stopped, so it can no longer write; its container is left over.
        Ok(Err(Unsettled::Unremoved(reason))) => Err(helper_error(format!(
            "the helper stopped but could not be removed ({reason}); remove the container \
             '{name}' before running the restore again"
        ))),
        Err(_) => Err(not_fenced(format!(
            "Docker did not stop and remove it within {}s",
            HELPER_SETTLE_BUDGET.as_secs()
        ))),
    }
}

/// Remove helper `name` after a failed or timed-out create or start,
/// within [`HELPER_SETTLE_BUDGET`]. `Err` says why it may still exist.
async fn settle_removal(docker: &Docker, name: &str) -> Result<(), String> {
    match tokio::time::timeout(HELPER_SETTLE_BUDGET, remove_helper(docker, name)).await {
        Ok(result) => result,
        Err(_) => Err(format!(
            "Docker did not remove it within {}s",
            HELPER_SETTLE_BUDGET.as_secs()
        )),
    }
}

/// Map a helper's end to an error, or `Ok(logs)` for a clean exit.
fn helper_outcome(
    service_id: i32,
    service: &str,
    deadline: Duration,
    end: HelperEnd,
    run: HelperRun,
) -> Result<String, ClusterRestoreNodeError> {
    let step = last_step(&run.logs).unwrap_or("start").to_string();
    match end {
        HelperEnd::Cancelled => Err(ClusterRestoreNodeError::Cancelled {
            service_id,
            service: service.to_string(),
            step,
        }),
        HelperEnd::TimedOut => Err(ClusterRestoreNodeError::TimedOut {
            service_id,
            service: service.to_string(),
            step,
            deadline_secs: deadline.as_secs(),
        }),
        HelperEnd::Unobserved(reason) => Err(ClusterRestoreNodeError::Helper {
            service_id,
            service: service.to_string(),
            helper: step.clone(),
            reason,
        }),
        HelperEnd::Exited if run.exit_code == 0 => Ok(run.logs),
        HelperEnd::Exited => {
            let mut detail = error_detail(&run.logs);
            if let Some(hint) = temps_docker_util::helper_limits::killed_helper_hint(run.exit_code)
            {
                detail = format!("{hint}. {detail}");
            }
            Err(ClusterRestoreNodeError::StepFailed {
                service_id,
                service: service.to_string(),
                step,
                exit_code: run.exit_code,
                detail,
            })
        }
    }
}

/// A helper container name unique to this run.
fn helper_name(service: &str, purpose: &str) -> String {
    format!(
        "temps-restore-{purpose}-{service}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

/// Step 1: fetch the backup into `stage.volume` and prove it starts (see the
/// module documentation). The volume is removed on every failure, so a
/// failed stage leaves nothing behind; on success the caller owns it.
pub async fn stage_cluster_backup(
    docker: &Docker,
    stage: &ClusterRestoreStage,
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Result<StagedClusterBackup, ClusterRestoreNodeError> {
    docker
        .create_volume(VolumeCreateRequest {
            name: Some(stage.volume.clone()),
            labels: Some(stage.volume_labels.clone()),
            ..Default::default()
        })
        .await
        .map_err(|source| ClusterRestoreNodeError::VolumeCreate {
            service_id: stage.service_id,
            service: stage.service.clone(),
            volume: stage.volume.clone(),
            source,
        })?;

    let mut env = stage.walg_env.clone();
    env.extend(fetch_env(&stage.fetch));
    env.push(format!(
        "TEMPS_RECOVERY_WAIT_SECS={}",
        stage.deadline.as_secs().max(60)
    ));
    let name = helper_name(&stage.service, "stage");
    let body = ContainerCreateBody {
        image: Some(stage.image.clone()),
        entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
        cmd: Some(vec![CLUSTER_STAGE_SCRIPT.to_string()]),
        env: Some(env),
        user: Some("root".to_string()),
        labels: Some(stage.labels.clone()),
        host_config: Some(temps_docker_util::helper_limits::with_helper_memory_limit(
            HostConfig {
                binds: Some(vec![format!("{}:/var/lib/postgresql", stage.volume)]),
                network_mode: stage.network_mode.clone(),
                ..Default::default()
            },
        )),
        ..Default::default()
    };
    info!(
        service_id = stage.service_id,
        service = %stage.service,
        volume = %stage.volume,
        helper = %name,
        "Staging the cluster backup in a scratch volume before touching any member"
    );
    let staged = match run_helper(
        docker,
        stage.service_id,
        &stage.service,
        &name,
        body,
        stage.deadline,
        is_cancelled,
    )
    .await
    .and_then(|(end, run)| {
        helper_outcome(stage.service_id, &stage.service, stage.deadline, end, run)
    }) {
        Ok(logs) => match parse_staged(&logs) {
            Some((system_identifier, databases)) => Ok(StagedClusterBackup {
                volume: stage.volume.clone(),
                system_identifier,
                databases,
            }),
            None => Err(ClusterRestoreNodeError::NoIdentity {
                service_id: stage.service_id,
                service: stage.service.clone(),
                detail: error_detail(&logs),
            }),
        },
        Err(error) => Err(error),
    };
    if staged.is_err() {
        remove_restore_volume(docker, stage.service_id, &stage.volume).await;
    }
    staged
}

/// Step 3: copy the staged data directory into `member_volume`, the data
/// volume of the member that must become primary, creating it. Refuses a
/// volume that already holds a data directory.
#[allow(
    clippy::too_many_arguments,
    reason = "one call site, every argument named there"
)]
pub async fn seed_member_volume(
    docker: &Docker,
    service_id: i32,
    service: &str,
    staged: &StagedClusterBackup,
    member_volume: &str,
    image: &str,
    labels: &HashMap<String, String>,
    deadline: Duration,
) -> Result<(), ClusterRestoreNodeError> {
    docker
        .create_volume(VolumeCreateRequest {
            name: Some(member_volume.to_string()),
            ..Default::default()
        })
        .await
        .map_err(|source| ClusterRestoreNodeError::VolumeCreate {
            service_id,
            service: service.to_string(),
            volume: member_volume.to_string(),
            source,
        })?;
    let name = helper_name(service, "seed");
    let body = ContainerCreateBody {
        image: Some(image.to_string()),
        entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
        cmd: Some(vec![SEED_SCRIPT.to_string()]),
        user: Some("root".to_string()),
        labels: Some(labels.clone()),
        host_config: Some(temps_docker_util::helper_limits::with_helper_memory_limit(
            HostConfig {
                binds: Some(vec![
                    format!("{}:/stage:ro", staged.volume),
                    format!("{member_volume}:/var/lib/postgresql"),
                ]),
                network_mode: Some("none".to_string()),
                ..Default::default()
            },
        )),
        ..Default::default()
    };
    // Past the destructive step nothing cancels: the copy finishes or fails.
    let (end, run) = run_helper(docker, service_id, service, &name, body, deadline, &|| {
        false
    })
    .await?;
    let logs = helper_outcome(service_id, service, deadline, end, run)?;
    if !logs.lines().any(|line| line.trim() == SEEDED_MARKER) {
        return Err(ClusterRestoreNodeError::StepFailed {
            service_id,
            service: service.to_string(),
            step: "seed".to_string(),
            exit_code: 0,
            detail: error_detail(&logs),
        });
    }
    Ok(())
}

/// The system identifier of the data directory of the running member
/// `container` (`pg_controldata`, so no login is needed).
pub async fn member_system_identifier(
    docker: &Docker,
    service_id: i32,
    service: &str,
    container: &str,
) -> Result<String, ClusterRestoreNodeError> {
    let identity_error = |reason: String| ClusterRestoreNodeError::MemberIdentity {
        service_id,
        service: service.to_string(),
        container: container.to_string(),
        reason,
    };
    let script = format!(
        "BIN=$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -n 1); \
         \"$BIN/pg_controldata\" -D {CLUSTER_PGDATA} | \
         sed -n 's/^Database system identifier:[[:space:]]*//p'"
    );
    let cancel = CancellationToken::new();
    let output = tokio::time::timeout(
        MEMBER_IDENTITY_TIMEOUT,
        run_walg_exec_as(
            docker,
            container,
            Some(POSTGRES_OS_USER),
            &script,
            &[],
            &cancel,
        ),
    )
    .await
    .map_err(|_| {
        identity_error(format!(
            "pg_controldata did not answer within {}s",
            MEMBER_IDENTITY_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|error| identity_error(error.to_string()))?;
    let sysid = output.stdout.trim();
    if output.exit_code != 0 || sysid.is_empty() || !sysid.bytes().all(|b| b.is_ascii_digit()) {
        return Err(identity_error(format!(
            "pg_controldata exited {} with '{}' {}",
            output.exit_code,
            sysid,
            output.stderr.trim()
        )));
    }
    Ok(sysid.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_staged_marker_gives_the_identity_and_databases() {
        let out = "temps-restore-step: fetch\nnoise\ntemps-restore-step: finish\n\
                   temps-restore-staged: 7412345678901234567 [\"appdb\", \"postgres\"]\n";
        assert_eq!(
            parse_staged(out),
            Some((
                "7412345678901234567".to_string(),
                vec!["appdb".to_string(), "postgres".to_string()]
            ))
        );
        // Names with spaces and commas read back whole.
        assert_eq!(
            parse_staged(
                "temps-restore-staged: 7412345678901234567 [\"my db\", \"a,b\", \"postgres\"]\n"
            ),
            Some((
                "7412345678901234567".to_string(),
                vec![
                    "my db".to_string(),
                    "a,b".to_string(),
                    "postgres".to_string()
                ]
            ))
        );
        assert_eq!(last_step(out), Some("finish"));
    }

    #[test]
    fn a_staged_marker_without_databases_or_with_a_bad_identifier() {
        assert_eq!(
            parse_staged("temps-restore-staged: 42 \n"),
            Some(("42".to_string(), vec![]))
        );
        assert_eq!(
            parse_staged("temps-restore-staged: 42 []\n"),
            Some(("42".to_string(), vec![]))
        );
        assert_eq!(
            parse_staged("temps-restore-staged: abc [\"appdb\"]\n"),
            None
        );
        // The old comma-separated form is not a JSON array.
        assert_eq!(
            parse_staged("temps-restore-staged: 42 appdb,postgres\n"),
            None
        );
        assert_eq!(parse_staged("temps-restore-step: recover\n"), None);
    }

    /// Run [`CLUSTER_STAGE_SCRIPT`]'s recovery probe with the real `sh`,
    /// against a `psql` that gives `answers` in turn, one per connection
    /// (`t` or `f`, or `x` to refuse it; the last one repeats). Recovery may
    /// take two rounds.
    fn run_recovery_probe(answers: &[&str]) -> std::process::Output {
        use std::os::unix::fs::PermissionsExt;
        let block = CLUSTER_STAGE_SCRIPT
            .split_once("# >>> recovery probe")
            .and_then(|(_, rest)| rest.split_once("# <<< recovery probe"))
            .and_then(|(block, _)| block.split_once('\n'))
            .map(|(_, block)| block)
            .expect("the script marks its recovery probe");
        let dir = tempfile::tempdir().expect("dir");
        let (stubs, bin) = (dir.path().join("stubs"), dir.path().join("bin"));
        std::fs::create_dir_all(&stubs).expect("stubs dir");
        std::fs::create_dir_all(&bin).expect("bin dir");
        std::fs::write(dir.path().join("answers"), answers.join("\n") + "\n").expect("answers");
        let executable = |path: std::path::PathBuf, body: &str| {
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write stub");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("executable");
        };
        executable(stubs.join("gosu"), "shift\nexec \"$@\"");
        executable(stubs.join("sleep"), "exit 0");
        executable(bin.join("pg_ctl"), "exit 0");
        executable(
            bin.join("psql"),
            r#"n=$(cat "$STATE/n" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$STATE/n"
answer=$(sed -n "${n}p" "$STATE/answers")
[ -n "$answer" ] || answer=$(tail -n 1 "$STATE/answers")
[ "$answer" = x ] && exit 2
echo "$answer""#,
        );
        let script = format!(
            "set -eu\nfail() {{ echo \"temps-restore-error: $1\" >&2; exit \"$2\"; }}\nDB=\n\
             {block}\necho \"probed through $DB\"\n"
        );
        std::process::Command::new("sh")
            .args(["-c", &script])
            .env("PATH", format!("{}:/usr/bin:/bin", stubs.display()))
            .env("BIN", &bin)
            .env("RUN", dir.path().join("run"))
            .env("PGDATA", dir.path().join("pgdata"))
            .env("STATE", dir.path())
            .env("TEMPS_RECOVERY_WAIT_SECS", "2")
            .output()
            .expect("run sh")
    }

    #[test]
    fn the_recovery_probe_falls_back_to_template1_and_says_why_it_gave_up() {
        // `postgres` was dropped by the backup: template1 answers.
        let fallback = run_recovery_probe(&["x", "f"]);
        assert!(fallback.status.success(), "{fallback:?}");
        assert_eq!(
            String::from_utf8_lossy(&fallback.stdout).trim(),
            "probed through template1"
        );

        let still = run_recovery_probe(&["t"]);
        assert_eq!(still.status.code(), Some(68), "{still:?}");
        assert!(
            String::from_utf8_lossy(&still.stderr).contains("still recovering"),
            "{still:?}"
        );

        // Answered once, then refused every connection: not "still
        // recovering", which it could no longer tell.
        let lost = run_recovery_probe(&["t", "x"]);
        assert_eq!(lost.status.code(), Some(68), "{lost:?}");
        let stderr = String::from_utf8_lossy(&lost.stderr);
        assert!(
            stderr.contains("stopped accepting connections")
                && stderr.contains("through the postgres database"),
            "{stderr}"
        );
        assert!(!stderr.contains("still recovering"), "{stderr}");

        let never = run_recovery_probe(&["x"]);
        assert_eq!(never.status.code(), Some(68), "{never:?}");
        assert!(
            String::from_utf8_lossy(&never.stderr).contains("accepted no connection"),
            "{never:?}"
        );
    }

    /// A wait that ended without Docker reporting an exit is never read as
    /// the helper's success, even when its log already holds the marker.
    #[test]
    fn an_unobserved_helper_end_is_a_failure_even_with_a_clean_log() {
        let run = HelperRun {
            exit_code: 0,
            logs: "temps-restore-step: finish\ntemps-restore-staged: 42 []\n".to_string(),
        };
        let outcome = helper_outcome(
            9,
            "orders",
            Duration::from_secs(5),
            HelperEnd::Unobserved("waiting for it failed: connection reset".to_string()),
            run,
        );
        assert!(
            matches!(
                &outcome,
                Err(ClusterRestoreNodeError::Helper { reason, .. }) if reason.contains("connection reset")
            ),
            "{:?}",
            outcome.as_ref().err().map(ToString::to_string)
        );
    }

    #[test]
    fn the_failed_step_is_the_last_announced_one() {
        let out = "temps-restore-step: prepare\ntemps-restore-step: fetch\n\
                   temps-restore-step: recover\nFATAL: could not locate required checkpoint record\n\
                   temps-restore-error: PostgreSQL did not start on the fetched backup\n";
        assert_eq!(last_step(out), Some("recover"));
        let detail = error_detail(out);
        assert!(detail.contains("PostgreSQL did not start"), "{detail}");
        assert!(detail.contains("checkpoint record"), "{detail}");
    }

    #[test]
    fn a_helper_end_maps_to_a_typed_error_naming_the_step() {
        let run = |exit_code, logs: &str| HelperRun {
            exit_code,
            logs: logs.to_string(),
        };
        let deadline = Duration::from_secs(5);
        let logs = "temps-restore-step: fetch\n";
        assert!(matches!(
            helper_outcome(3, "orders", deadline, HelperEnd::Exited, run(1, logs)),
            Err(ClusterRestoreNodeError::StepFailed { ref step, exit_code: 1, .. }) if step == "fetch"
        ));
        assert!(matches!(
            helper_outcome(3, "orders", deadline, HelperEnd::TimedOut, run(-1, logs)),
            Err(ClusterRestoreNodeError::TimedOut { deadline_secs: 5, ref step, .. }) if step == "fetch"
        ));
        assert!(matches!(
            helper_outcome(3, "orders", deadline, HelperEnd::Cancelled, run(-1, logs)),
            Err(ClusterRestoreNodeError::Cancelled { .. })
        ));
        assert_eq!(
            helper_outcome(3, "orders", deadline, HelperEnd::Exited, run(0, logs)).ok(),
            Some(logs.to_string())
        );
        let killed = helper_outcome(3, "orders", deadline, HelperEnd::Exited, run(137, logs))
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(killed.contains("memory limit"), "{killed}");
    }

    #[test]
    fn the_fetch_selection_never_goes_through_the_shell() {
        assert_eq!(
            fetch_env(&StageFetch::Snapshot("base_0001; rm -rf /".to_string())),
            vec![
                "TEMPS_FETCH_MODE=snapshot".to_string(),
                "TEMPS_FETCH_SNAPSHOT=base_0001; rm -rf /".to_string()
            ]
        );
        assert_eq!(
            fetch_env(&StageFetch::Latest),
            vec!["TEMPS_FETCH_MODE=latest".to_string()]
        );
        assert!(CLUSTER_STAGE_SCRIPT.contains(r#""$TEMPS_FETCH_SNAPSHOT""#));
        assert!(CLUSTER_STAGE_SCRIPT.contains(r#"--target-user-data "$TEMPS_FETCH_USER_DATA""#));
    }

    /// The staged files are a stopped primary with no recovery left: the
    /// script promotes them, then drops the recovery settings, so a member
    /// started on them registers as the primary instead of waiting.
    #[test]
    fn the_stage_script_promotes_then_drops_recovery() {
        let promote = CLUSTER_STAGE_SCRIPT
            .find("recovery_target_action = 'promote'")
            .unwrap_or(usize::MAX);
        let stop = CLUSTER_STAGE_SCRIPT.find("-m fast -w").unwrap_or(0);
        let finish = CLUSTER_STAGE_SCRIPT.find("step finish").unwrap_or(0);
        assert!(promote < stop && stop < finish);
        let after_finish = &CLUSTER_STAGE_SCRIPT[finish..];
        assert!(after_finish.contains(r#"rm -f "$PGDATA/recovery.signal""#));
        assert!(!after_finish.contains("restore_command"));
    }
}

#[cfg(test)]
#[cfg(feature = "docker-tests")]
mod docker_tests;
