// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Report which route changes a separate proxy process has applied.
//!
//! In the split topology `temps proxy` serves traffic from its own route
//! table, reloaded when it receives the route `NOTIFY`. The process that
//! retires a replica (a drain, a deploy) cannot see that table, so it used to
//! stop the container after its *own* reload, while this process could still
//! be routing to it: a failed `NOTIFY` was only logged, and PostgreSQL does
//! not replay one to a session that was reconnecting.
//!
//! Two tasks run every [`ACK_INTERVAL`], independently of each other:
//!
//! - the heartbeat writes the change the table has published and a fresh
//!   `heartbeat_at` to this process's row in `proxy_route_state`;
//! - the catch-up reads the latest route change (`route_change_seq`) and
//!   reloads the routes when the table has not applied it yet, so a missed
//!   `NOTIFY` is recovered within seconds instead of at the listener's idle
//!   reload.
//!
//! They are separate so a slow reload (custom-route upstreams that time out
//! can hold one for tens of seconds) never stops the heartbeat: the row keeps
//! reporting the previous change, and the waiter keeps waiting for this
//! process instead of taking it for stopped.
//!
//! The process that retired a replica takes the next sequence value after
//! its change committed and waits until every row with a recent heartbeat
//! has applied it (`temps-deployments`, `route_confirm`). A process that
//! stopped stops heartbeating and is no longer waited for once its heartbeat
//! is older than the liveness window.
//!
//! Load: one sequence read and one single-row upsert per interval per proxy
//! process, plus a reload only when a change was missed. Nothing on the
//! request path.

use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, Statement};
use temps_core::log_transitions::{FailureLatch, FailureLog};
use tracing::{debug, error, info, warn};

use crate::route_table::CachedPeerTable;

/// How often a proxy process compares its applied change with the latest
/// one and refreshes its heartbeat. Bounds how long a missed `NOTIFY` keeps
/// a retired replica in this process's routes, and how long retiring a
/// replica waits for an acknowledgement that is already true.
pub const ACK_INTERVAL: Duration = Duration::from_secs(2);

/// Longest a single database statement of a tick may take, so a stalled
/// database delays the next tick instead of wedging the task.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Rows of processes silent for longer than this are deleted when a proxy
/// process starts. Every restart writes a new row, and a stopped process
/// never deletes its own; far past the liveness window, so no live process
/// loses its row.
const STALE_ROW_AGE_HOURS: i32 = 24;

/// The latest route change: the last value `route_change_seq` handed out, or
/// 0 before the first one. Not transactional: a value is visible as soon as
/// `nextval` returned it, which is what lets a reader that sees it conclude
/// the change it numbers had already committed.
pub async fn read_route_change<C: ConnectionTrait>(db: &C) -> Result<i64, DbErr> {
    let row = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END AS change \
             FROM route_change_seq"
                .to_string(),
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("route_change_seq returned no row".to_string()))?;
    row.try_get::<i64>("", "change")
}

/// Whether a table that applied `applied` must reload to apply `latest`.
fn needs_catch_up(applied: i64, latest: i64) -> bool {
    latest > applied
}

/// Why one acknowledgement tick did not complete.
#[derive(Debug, thiserror::Error)]
enum AckError {
    #[error("Failed to read route_change_seq for proxy process {process_id}: {source}")]
    ReadChange {
        process_id: uuid::Uuid,
        #[source]
        source: DbErr,
    },
    #[error(
        "Failed to reload routes in proxy process {process_id} to apply route change \
         {latest} (applied {applied}): {reason}"
    )]
    Reload {
        process_id: uuid::Uuid,
        latest: i64,
        applied: i64,
        reason: String,
    },
    #[error(
        "Failed to record applied route change {applied} for proxy process {process_id} in \
         proxy_route_state: {source}"
    )]
    Record {
        process_id: uuid::Uuid,
        applied: i64,
        #[source]
        source: DbErr,
    },
    #[error(
        "Failed to delete proxy_route_state rows silent for over {max_age_hours}h at the start \
         of proxy process {process_id}: {source}"
    )]
    Prune {
        process_id: uuid::Uuid,
        max_age_hours: i32,
        #[source]
        source: DbErr,
    },
    #[error("Proxy route acknowledgement step '{step}' for process {process_id} timed out after {timeout_secs}s")]
    Timeout {
        process_id: uuid::Uuid,
        step: &'static str,
        timeout_secs: u64,
    },
}

/// One proxy process's identity and its route table.
struct AckState {
    process_id: uuid::Uuid,
    hostname: String,
    pid: i64,
    peer_table: Arc<CachedPeerTable>,
    db: Arc<DatabaseConnection>,
}

impl AckState {
    /// Catch up with the latest route change if needed, then record what the
    /// table has applied and refresh the heartbeat: one round of both tasks.
    #[cfg(test)]
    async fn tick(&self) -> Result<(), AckError> {
        self.catch_up().await?;
        self.record().await
    }

    /// Reload the routes when the table has not applied the latest route
    /// change.
    async fn catch_up(&self) -> Result<(), AckError> {
        let process_id = self.process_id;
        let latest = bounded(process_id, "read latest change", async {
            read_route_change(self.db.as_ref())
                .await
                .map_err(|source| AckError::ReadChange { process_id, source })
        })
        .await?;
        let applied = self.peer_table.applied_route_change();
        if needs_catch_up(applied, latest) {
            info!(
                %process_id,
                applied,
                latest,
                "This proxy has not applied the latest route change (a route NOTIFY was missed \
                 or is still in flight); reloading routes"
            );
            // The reload itself is bounded by the route table's own queries;
            // it reads the sequence again first, so it records at least
            // `latest`.
            self.peer_table
                .load_routes()
                .await
                .map_err(|error| AckError::Reload {
                    process_id,
                    latest,
                    applied,
                    reason: error.to_string(),
                })?;
        }
        Ok(())
    }

    /// Delete the rows of processes that stopped long ago. Best effort: a
    /// failure only leaves rows the wait ignores anyway.
    async fn prune_stale_rows(&self) {
        let pruned = bounded(self.process_id, "prune stale rows", async {
            self.db
                .execute(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "DELETE FROM proxy_route_state \
                     WHERE heartbeat_at < now() - make_interval(hours => $1)",
                    [STALE_ROW_AGE_HOURS.into()],
                ))
                .await
                .map(|result| result.rows_affected())
                .map_err(|source| AckError::Prune {
                    process_id: self.process_id,
                    max_age_hours: STALE_ROW_AGE_HOURS,
                    source,
                })
        })
        .await;
        match pruned {
            Ok(0) => {}
            Ok(rows) => debug!(
                process_id = %self.process_id,
                rows,
                "Removed the route acknowledgement rows of proxy processes that stopped"
            ),
            Err(error) => debug!("{error}; stale rows are kept and ignored"),
        }
    }

    async fn record(&self) -> Result<(), AckError> {
        let process_id = self.process_id;
        let applied = self.peer_table.applied_route_change();
        bounded(process_id, "record applied change", async {
            self.db
                .execute(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "INSERT INTO proxy_route_state \
                     (process_id, hostname, pid, applied_change, started_at, heartbeat_at) \
                     VALUES ($1, $2, $3, $4, now(), now()) \
                     ON CONFLICT (process_id) DO UPDATE SET \
                     applied_change = GREATEST(proxy_route_state.applied_change, \
                     EXCLUDED.applied_change), heartbeat_at = now()",
                    [
                        process_id.into(),
                        self.hostname.clone().into(),
                        self.pid.into(),
                        applied.into(),
                    ],
                ))
                .await
                .map(|_| ())
                .map_err(|source| AckError::Record {
                    process_id,
                    applied,
                    source,
                })
        })
        .await
    }
}

async fn bounded<T>(
    process_id: uuid::Uuid,
    step: &'static str,
    operation: impl std::future::Future<Output = Result<T, AckError>>,
) -> Result<T, AckError> {
    tokio::time::timeout(STATEMENT_TIMEOUT, operation)
        .await
        .map_err(|_| AckError::Timeout {
            process_id,
            step,
            timeout_secs: STATEMENT_TIMEOUT.as_secs(),
        })?
}

/// Reports the route changes this process's route table has applied, so a
/// replica it may still route to is not stopped before it stops doing so.
/// Run by the split-mode `temps proxy`; `temps serve` confirms its own
/// in-process proxy's reload directly and does not need it.
pub struct ProxyRouteAck {
    state: Arc<AckState>,
    task_handles: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl ProxyRouteAck {
    /// `hostname` names this process in the logs of a drain or deploy that
    /// waited for it. Turns on route change tracking on `peer_table`; build
    /// it before the first route load so that load is counted.
    pub fn new(
        peer_table: Arc<CachedPeerTable>,
        db: Arc<DatabaseConnection>,
        hostname: String,
    ) -> Self {
        peer_table.enable_route_change_tracking();
        Self {
            state: Arc::new(AckState {
                process_id: uuid::Uuid::new_v4(),
                hostname,
                pid: i64::from(std::process::id()),
                peer_table,
                db,
            }),
            task_handles: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// This process's row key in `proxy_route_state`.
    pub fn process_id(&self) -> uuid::Uuid {
        self.state.process_id
    }

    /// Spawn the heartbeat and catch-up loops. Keep `self` alive for the
    /// process's lifetime: dropping it stops both.
    pub fn start(&self) {
        let heartbeat = {
            let state = self.state.clone();
            tokio::spawn(async move {
                info!(
                    process_id = %state.process_id,
                    hostname = %state.hostname,
                    pid = state.pid,
                    interval_secs = ACK_INTERVAL.as_secs(),
                    "Reporting applied route changes so retired replicas are stopped only after \
                     this proxy stops routing to them"
                );
                state.prune_stale_rows().await;
                run_every(&state, Loop::Heartbeat).await;
            })
        };
        let catch_up = {
            let state = self.state.clone();
            tokio::spawn(async move {
                run_every(&state, Loop::CatchUp).await;
            })
        };
        if let Ok(mut handles) = self.task_handles.lock() {
            handles.push(heartbeat);
            handles.push(catch_up);
        }
    }

    /// Stop both loops. Its row stops heartbeating and is ignored once older
    /// than the liveness window.
    pub fn shutdown(&self) {
        if let Ok(mut handles) = self.task_handles.lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
    }
}

/// The two independent loops of a proxy process.
#[derive(Debug, Clone, Copy)]
enum Loop {
    /// Write the published change and refresh the heartbeat.
    Heartbeat,
    /// Reload when the latest route change is not applied yet.
    CatchUp,
}

impl Loop {
    fn describe(self) -> &'static str {
        match self {
            Loop::Heartbeat => "report applied route changes",
            Loop::CatchUp => "catch up with missed route changes",
        }
    }
}

/// Run one loop every [`ACK_INTERVAL`], forever, logging failures by their
/// transitions (first failure, reminders, recovery) rather than every tick.
async fn run_every(state: &AckState, which: Loop) {
    let what = which.describe();
    let failures = FailureLatch::default();
    let mut interval = tokio::time::interval(ACK_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let step = match which {
            Loop::Heartbeat => state.record().await,
            Loop::CatchUp => state.catch_up().await,
        };
        match step {
            Ok(()) => {
                if let Some(previous) = failures.record_success() {
                    info!(
                        process_id = %state.process_id,
                        previous_failures = previous,
                        "Proxy route acknowledgement recovered: {what}"
                    );
                }
            }
            Err(error) => match failures.record_failure() {
                FailureLog::Started => warn!(
                    "Could not {what}: {error}; drains and deploys may wait for this proxy \
                     until it reports again"
                ),
                FailureLog::Reminder { consecutive } => error!(
                    consecutive_failures = consecutive,
                    "Still failing to {what}: {error}"
                ),
                FailureLog::Suppressed { consecutive } => debug!(
                    consecutive_failures = consecutive,
                    "Failed to {what}: {error}"
                ),
            },
        }
    }
}

impl Drop for ProxyRouteAck {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_test_utils::TestDatabase;

    async fn database_or_skip() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping proxy route ack test: Docker runtime unavailable: {error}");
                None
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        }
    }

    async fn next_change(db: &DatabaseConnection) -> i64 {
        db.query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT nextval('route_change_seq') AS change".to_string(),
        ))
        .await
        .expect("nextval")
        .expect("a row")
        .try_get::<i64>("", "change")
        .expect("change column")
    }

    async fn stored(db: &DatabaseConnection, process_id: uuid::Uuid) -> Option<i64> {
        db.query_one(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT applied_change FROM proxy_route_state WHERE process_id = $1",
            [process_id.into()],
        ))
        .await
        .expect("read proxy_route_state")
        .map(|row| row.try_get::<i64>("", "applied_change").expect("column"))
    }

    #[test]
    fn catches_up_only_when_behind() {
        assert!(needs_catch_up(0, 1));
        assert!(needs_catch_up(4, 7));
        assert!(!needs_catch_up(7, 7));
        assert!(!needs_catch_up(8, 7));
    }

    /// The sequence reads 0 before its first value, then the last value
    /// handed out.
    #[tokio::test]
    async fn the_latest_change_follows_the_sequence() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        assert_eq!(read_route_change(db.as_ref()).await.expect("read"), 0);
        let first = next_change(&db).await;
        assert_eq!(read_route_change(db.as_ref()).await.expect("read"), first);
        let second = next_change(&db).await;
        assert!(second > first);
        assert_eq!(read_route_change(db.as_ref()).await.expect("read"), second);
    }

    /// A route change this process missed the NOTIFY for (nothing reloaded
    /// the table after it) is applied by the next tick, and the row reports
    /// it, so a drain waiting for it can stop the replica.
    #[tokio::test]
    async fn a_missed_route_change_is_applied_and_reported_by_the_next_tick() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        let table = Arc::new(CachedPeerTable::new(db.clone()));
        table.set_route_generation_role(crate::RouteGenerationRole::Local);
        let ack = ProxyRouteAck::new(table.clone(), db.clone(), "proxy-a".to_string());
        table.load_routes().await.expect("first load");
        assert_eq!(table.applied_route_change(), 0);

        ack.state.tick().await.expect("first tick");
        assert_eq!(stored(&db, ack.process_id()).await, Some(0));

        // A drain retires a replica and numbers its change; no NOTIFY
        // reaches this process.
        let change = next_change(&db).await;
        assert_eq!(table.applied_route_change(), 0, "nothing reloaded yet");

        ack.state.tick().await.expect("catch-up tick");
        assert_eq!(table.applied_route_change(), change);
        assert_eq!(stored(&db, ack.process_id()).await, Some(change));
    }

    /// A reload driven by the NOTIFY counts as well: the tick then only
    /// records it, and an untracked table never counts a reload.
    #[tokio::test]
    async fn a_notified_reload_is_recorded_and_untracked_tables_count_nothing() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        let untracked = CachedPeerTable::new(db.clone());
        untracked.set_route_generation_role(crate::RouteGenerationRole::Local);
        let table = Arc::new(CachedPeerTable::new(db.clone()));
        table.set_route_generation_role(crate::RouteGenerationRole::Local);
        let ack = ProxyRouteAck::new(table.clone(), db.clone(), "proxy-b".to_string());

        let change = next_change(&db).await;
        table.load_routes().await.expect("notified reload");
        untracked.load_routes().await.expect("untracked reload");
        assert_eq!(table.applied_route_change(), change);
        assert_eq!(untracked.applied_route_change(), 0);

        ack.state.record().await.expect("record");
        assert_eq!(stored(&db, ack.process_id()).await, Some(change));
    }

    async fn heartbeat_age_secs(db: &DatabaseConnection, process_id: uuid::Uuid) -> f64 {
        db.query_one(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXTRACT(EPOCH FROM now() - heartbeat_at)::float8 AS age \
             FROM proxy_route_state WHERE process_id = $1",
            [process_id.into()],
        ))
        .await
        .expect("read heartbeat")
        .expect("a row")
        .try_get::<f64>("", "age")
        .expect("age column")
    }

    /// A reload that takes longer than the liveness window does not stop the
    /// heartbeat: the row stays fresh and keeps reporting the previous
    /// change, so a waiter keeps waiting for this process instead of taking
    /// it for stopped and approving the teardown.
    #[tokio::test]
    async fn a_slow_catch_up_reload_does_not_stop_the_heartbeat() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        let table = Arc::new(CachedPeerTable::new(db.clone()));
        table.set_route_generation_role(crate::RouteGenerationRole::Local);
        let ack = ProxyRouteAck::new(table.clone(), db.clone(), "proxy-d".to_string());
        table.load_routes().await.expect("first load");
        ack.start();

        // The catch-up reload for this change blocks on the reload lock.
        let held = table.hold_reload_lock().await;
        let change = next_change(&db).await;
        tokio::time::sleep(ACK_INTERVAL * 4).await;

        assert_eq!(stored(&db, ack.process_id()).await, Some(0));
        let age = heartbeat_age_secs(&db, ack.process_id()).await;
        assert!(
            age < (ACK_INTERVAL * 2).as_secs_f64(),
            "the heartbeat stalled behind the reload: {age}s old"
        );

        drop(held);
        let deadline = tokio::time::Instant::now() + ACK_INTERVAL * 5;
        while stored(&db, ack.process_id()).await != Some(change) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the change was not reported once the reload could run"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        ack.shutdown();
    }

    /// A reload that kept the previous path routes (their read failed) does
    /// not count as applying the route change: those routes may still select
    /// a retired replica.
    #[tokio::test]
    async fn a_reload_that_kept_stale_path_routes_does_not_apply_the_change() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        let table = Arc::new(CachedPeerTable::new(db.clone()));
        table.set_route_generation_role(crate::RouteGenerationRole::Local);
        let _ack = ProxyRouteAck::new(table.clone(), db.clone(), "proxy-e".to_string());
        db.execute_unprepared("DROP TABLE project_group_routes CASCADE")
            .await
            .expect("make the path-route read fail");

        let change = next_change(&db).await;
        table
            .load_routes()
            .await
            .expect("reload keeps the previous path routes");

        assert_eq!(table.applied_route_change(), 0);
        assert!(change > 0);
    }

    /// A starting process removes the rows of processes silent for a day,
    /// and keeps those of processes that heartbeat recently.
    #[tokio::test]
    async fn rows_of_long_stopped_processes_are_pruned() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        let stopped = uuid::Uuid::new_v4();
        let recent = uuid::Uuid::new_v4();
        for (process_id, silent_hours) in [(stopped, 48), (recent, 1)] {
            db.execute(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO proxy_route_state (process_id, hostname, pid, heartbeat_at) \
                 VALUES ($1, 'proxy-old', 1, now() - make_interval(hours => $2))",
                [process_id.into(), silent_hours.into()],
            ))
            .await
            .expect("insert row");
        }
        let table = Arc::new(CachedPeerTable::new(db.clone()));
        let ack = ProxyRouteAck::new(table, db.clone(), "proxy-c".to_string());

        ack.state.prune_stale_rows().await;

        assert_eq!(stored(&db, stopped).await, None);
        assert_eq!(stored(&db, recent).await, Some(0));
    }
}
