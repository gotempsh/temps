// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Waiting for the proxy to stop routing to replicas before they are stopped.
//!
//! `deployment_containers` has no NOTIFY trigger, so soft-deleting a replica's
//! row changes nothing in the proxy until its route table is reloaded. Stopping
//! the container before that sends requests to a replica that is gone, so a
//! drain retires rows first, asks for a reload and waits for the proxy to
//! confirm it, and only then stops the container with its grace period.
//!
//! A proxy in a separate process (`temps proxy` beside `temps serve
//! --role=console`) cannot answer the in-process confirmation. Retiring code
//! numbers its change from `route_change_seq` once the rows are committed and
//! waits until every such process with a recent heartbeat reports, in
//! `proxy_route_state`, that it has applied that change
//! (`temps_routes::proxy_route_ack`). On a timeout the processes still
//! behind are named in the log and the containers are stopped anyway, after
//! their grace period, as before: a live proxy that cannot apply a change for
//! that long is failing to read its routes at all, and holding the drain or
//! the deploy would not fix it.

use std::time::Duration;

use sea_orm::ConnectionTrait;
use temps_core::{ForceRouteReloadJob, Job, JobQueue, QueueError};
use tracing::{debug, warn};

use super::DeploymentService;

/// How long a drain waits for the proxy to confirm it stopped routing to the
/// replicas it retired. Past this the containers are still stopped with their
/// grace period, which covers a reload that was only late.
pub const ROUTE_REMOVAL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

/// How long retiring replicas waits for separate proxy processes to apply
/// the change. A live proxy compares its applied change with the latest one
/// every 2 seconds and reports it, so this covers several missed rounds.
pub const PROXY_ROUTE_APPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// A proxy process whose heartbeat is older than this has stopped (or lost
/// the database) and is not waited for. Several heartbeat intervals, so one
/// slow round does not drop a live proxy from the wait.
const PROXY_LIVENESS_WINDOW_SECS: i64 = 15;

/// How often the wait re-reads `proxy_route_state`.
const PROXY_POLL_INTERVAL: Duration = Duration::from_millis(500);

impl DeploymentService {
    /// Ask every proxy to reload its routes now that replicas of `deployment_id`
    /// are out of routing, wait up to `timeout` for this process's proxy to
    /// confirm, then up to [`PROXY_ROUTE_APPLY_TIMEOUT`] for every separate
    /// proxy process to apply the change. `true` once all confirmed; `false`
    /// when any did not in time or the request could not be made.
    pub async fn confirm_routes_reloaded(
        &self,
        environment_id: i32,
        deployment_id: i32,
        timeout: Duration,
    ) -> bool {
        // Numbered before the reload request and the NOTIFY, so a reload
        // either one triggers reads a value at or above it. Bounded by the
        // local confirmation's budget, so a stalled database cannot hold the
        // drain before any deadline starts.
        let change = number_route_change(self.db.as_ref(), timeout).await;
        let local = reload_and_confirm(
            self.queue_service.as_ref(),
            self.db.as_ref(),
            environment_id,
            deployment_id,
            timeout,
        )
        .await;
        let separate = match change {
            Some(change) => {
                wait_for_proxy_processes(self.db.as_ref(), change, PROXY_ROUTE_APPLY_TIMEOUT)
                    .await
                    .is_applied()
            }
            None => false,
        };
        local && separate
    }
}

/// Number a route change that has committed: the next `route_change_seq`
/// value. `None` when the sequence cannot be read within `limit`; nothing can
/// then be waited for, and the caller proceeds as it did before proxies
/// reported.
async fn number_route_change<C: ConnectionTrait>(db: &C, limit: Duration) -> Option<i64> {
    let row = tokio::time::timeout(
        limit,
        db.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT nextval('route_change_seq') AS change".to_string(),
        )),
    )
    .await;
    let Ok(row) = row else {
        warn!(
            timeout_secs = limit.as_secs(),
            "Numbering the route change in route_change_seq timed out; not waiting for separate proxy processes"
        );
        return None;
    };
    match row {
        Ok(Some(row)) => match row.try_get::<i64>("", "change") {
            Ok(change) => Some(change),
            Err(error) => {
                warn!(%error, "route_change_seq returned no usable value; not waiting for separate proxy processes");
                None
            }
        },
        Ok(None) => {
            warn!("route_change_seq returned no row; not waiting for separate proxy processes");
            None
        }
        Err(error) => {
            warn!(%error, "Could not number the route change in route_change_seq; not waiting for separate proxy processes");
            None
        }
    }
}

/// A separate proxy process that has not applied a route change yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaggingProxy {
    pub process_id: uuid::Uuid,
    pub hostname: String,
    pub pid: i64,
    pub applied_change: i64,
}

/// What waiting for separate proxy processes ended with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProxyApplyOutcome {
    /// Every live proxy process has applied the change (none may exist).
    Applied { live: usize },
    /// These live processes had not applied it when the wait ended.
    TimedOut { lagging: Vec<LaggingProxy> },
    /// `proxy_route_state` could not be read until the wait ended.
    Unreadable { error: String },
}

impl ProxyApplyOutcome {
    pub(crate) fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }
}

/// Live proxy processes and those of them that have not applied `change`.
async fn proxy_processes_behind<C: ConnectionTrait>(
    db: &C,
    change: i64,
) -> Result<(usize, Vec<LaggingProxy>), sea_orm::DbErr> {
    let rows = db
        .query_all(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT process_id, hostname, pid, applied_change FROM proxy_route_state \
             WHERE heartbeat_at > now() - make_interval(secs => $1) ORDER BY started_at",
            [(PROXY_LIVENESS_WINDOW_SECS as f64).into()],
        ))
        .await?;
    let live = rows.len();
    let mut lagging = Vec::new();
    for row in rows {
        let applied_change = row.try_get::<i64>("", "applied_change")?;
        if applied_change < change {
            lagging.push(LaggingProxy {
                process_id: row.try_get("", "process_id")?,
                hostname: row.try_get("", "hostname")?,
                pid: row.try_get("", "pid")?,
                applied_change,
            });
        }
    }
    Ok((live, lagging))
}

/// Wait until every live separate proxy process has applied `change`, up to
/// `timeout`. Logs which processes were still behind when it gives up.
pub(crate) async fn wait_for_proxy_processes<C: ConnectionTrait>(
    db: &C,
    change: i64,
    timeout: Duration,
) -> ProxyApplyOutcome {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = ProxyApplyOutcome::Unreadable {
        error: "proxy_route_state was not read before the deadline".to_string(),
    };
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, proxy_processes_behind(db, change)).await {
            Ok(Ok((live, lagging))) if lagging.is_empty() => {
                if live > 0 {
                    debug!(
                        change,
                        live, "Every separate proxy process applied the route change"
                    );
                }
                return ProxyApplyOutcome::Applied { live };
            }
            Ok(Ok((_, lagging))) => last = ProxyApplyOutcome::TimedOut { lagging },
            Ok(Err(error)) => {
                last = ProxyApplyOutcome::Unreadable {
                    error: error.to_string(),
                }
            }
            Err(_) => break,
        }
        if tokio::time::Instant::now() + PROXY_POLL_INTERVAL >= deadline {
            break;
        }
        tokio::time::sleep(PROXY_POLL_INTERVAL).await;
    }
    match &last {
        ProxyApplyOutcome::TimedOut { lagging } => {
            for proxy in lagging {
                warn!(
                    change,
                    process_id = %proxy.process_id,
                    hostname = %proxy.hostname,
                    pid = proxy.pid,
                    applied_change = proxy.applied_change,
                    timeout_secs = timeout.as_secs(),
                    "A separate proxy process did not apply the route change that retired \
                     replicas in time; they are stopped after their grace period anyway"
                );
            }
        }
        ProxyApplyOutcome::Unreadable { error } => warn!(
            change,
            %error,
            timeout_secs = timeout.as_secs(),
            "Could not read which route changes separate proxy processes applied; retired \
             replicas are stopped after their grace period anyway"
        ),
        ProxyApplyOutcome::Applied { .. } => {}
    }
    last
}

/// Number a committed route change and wait for every separate proxy
/// process to apply it, for code that retires replicas after its own
/// confirmation (a deploy tearing down the previous deployment). `true` when
/// all applied it, or none exist.
pub(crate) async fn wait_for_separate_proxies<C: ConnectionTrait>(
    db: &C,
    timeout: Duration,
) -> bool {
    // One budget for numbering and waiting.
    let deadline = tokio::time::Instant::now() + timeout;
    match number_route_change(db, timeout).await {
        Some(change) => {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            wait_for_proxy_processes(db, change, remaining)
                .await
                .is_applied()
        }
        None => false,
    }
}

/// Whether `job` is the proxy's confirmation of the reload asked for with
/// `request_id`. Every reload reads the whole route table, but only the one
/// asked for after the rows changed proves they are gone: a reload already
/// running when they changed may confirm the same environment and deployment.
fn confirms(job: &Job, request_id: uuid::Uuid) -> bool {
    matches!(
        job,
        Job::RouteTableUpdated(update) if update.request_id == Some(request_id)
    )
}

async fn reload_and_confirm(
    queue: &dyn JobQueue,
    db: &sea_orm::DatabaseConnection,
    environment_id: i32,
    deployment_id: i32,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let request_id = uuid::Uuid::new_v4();
    // Subscribed before asking, so the confirmation can't be missed.
    let mut receiver = queue.subscribe();
    let asked = tokio::time::timeout_at(
        deadline,
        queue.send(Job::ForceRouteReload(ForceRouteReloadJob {
            environment_id: Some(environment_id),
            deployment_id: Some(deployment_id),
            request_id: Some(request_id),
        })),
    )
    .await;
    // A proxy in another process learns through the route NOTIFY channel,
    // sent even when the queue refused the request. The payload is a bound
    // parameter; the channel name is a literal.
    let payload = serde_json::json!({
        "action": "ENVIRONMENT_UPDATE",
        "environment_id": environment_id,
        "project_id": 0,
        "deployment_id": deployment_id,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });
    let notified = tokio::time::timeout_at(
        deadline,
        db.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_notify('project_route_change', $1)",
            [payload.to_string().into()],
        )),
    )
    .await;
    match notified {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => warn!(
            environment_id,
            deployment_id,
            %error,
            "Could not notify other processes to reload their routes after retiring replicas"
        ),
        Err(_) => warn!(
            environment_id,
            deployment_id,
            timeout_secs = timeout.as_secs(),
            "Notifying other processes to reload their routes did not finish in time"
        ),
    }
    let failure = match asked {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.to_string()),
        Err(_) => Some(format!("not queued within {} seconds", timeout.as_secs())),
    };
    if let Some(error) = failure {
        warn!(
            environment_id,
            deployment_id,
            %error,
            "Could not ask the proxy to reload its routes after retiring replicas"
        );
        // Nothing was queued, so no confirmation is coming.
        return false;
    }
    loop {
        match tokio::time::timeout_at(deadline, receiver.recv()).await {
            Ok(Ok(job)) if confirms(&job, request_id) => {
                debug!(
                    environment_id,
                    deployment_id, "The proxy confirmed it reloaded its routes"
                );
                return true;
            }
            Ok(Ok(_)) => {}
            Ok(Err(QueueError::ChannelClosed)) => return false,
            // Lagged: events were dropped, the channel is alive, keep waiting.
            Ok(Err(_)) => {}
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::Arc;
    use temps_core::RouteTableUpdatedJob;

    fn db() -> sea_orm::DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection()
    }

    fn updated(request_id: Option<uuid::Uuid>) -> Job {
        Job::RouteTableUpdated(RouteTableUpdatedJob {
            environment_id: Some(2),
            deployment_id: Some(3),
            route_count: 3,
            request_id,
        })
    }

    /// A reload already running when the rows changed confirms the same
    /// environment and deployment; only the token tells the two apart.
    #[test]
    fn only_the_reload_asked_for_confirms() {
        let token = uuid::Uuid::new_v4();
        assert!(confirms(&updated(Some(token)), token));
        assert!(!confirms(&updated(None), token));
        assert!(!confirms(&updated(Some(uuid::Uuid::new_v4())), token));
        assert!(!confirms(
            &Job::ForceRouteReload(ForceRouteReloadJob {
                environment_id: Some(2),
                deployment_id: Some(3),
                request_id: Some(token),
            }),
            token
        ));
    }

    /// A proxy answering the reload, as the route reload subscriber does: an
    /// unrelated reload first, then the one asked for.
    #[tokio::test]
    async fn waits_for_the_proxy_to_confirm_the_reload() {
        let (sender, _keep) = tokio::sync::broadcast::channel(16);
        let queue: Arc<dyn JobQueue> = Arc::new(temps_queue::BroadcastQueueService::new(sender));
        let mut proxy = queue.subscribe();
        let answering = queue.clone();
        let proxy_task = tokio::spawn(async move {
            while let Ok(job) = proxy.recv().await {
                if let Job::ForceRouteReload(request) = job {
                    // An earlier reload for the same deployment, then ours.
                    answering.send(updated(None)).await.ok();
                    answering.send(updated(request.request_id)).await.ok();
                    break;
                }
            }
        });
        assert!(reload_and_confirm(queue.as_ref(), &db(), 2, 3, Duration::from_secs(5)).await);
        proxy_task.await.expect("the proxy task finishes");
    }

    /// A queue that refuses every send, as a saturated durable queue does.
    struct RefusingQueue {
        sender: tokio::sync::broadcast::Sender<Job>,
    }

    #[async_trait::async_trait]
    impl JobQueue for RefusingQueue {
        async fn send(&self, _job: Job) -> Result<(), QueueError> {
            Err(QueueError::ChannelClosed)
        }

        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            JobQueue::subscribe(&temps_queue::BroadcastQueueService::new(
                self.sender.clone(),
            ))
        }
    }

    /// Other processes still get the NOTIFY when this process's queue refuses
    /// the reload request, and the drain does not wait for a confirmation
    /// that cannot come.
    #[tokio::test]
    async fn a_refused_request_still_notifies_other_processes() {
        let (sender, _keep) = tokio::sync::broadcast::channel(16);
        let queue = RefusingQueue { sender };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let started = tokio::time::Instant::now();
        assert!(!reload_and_confirm(&queue, &db, 2, 3, Duration::from_secs(30)).await);
        assert!(started.elapsed() < Duration::from_secs(5));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("pg_notify"), "{log}");
    }

    async fn database_or_skip() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping proxy route apply test: Docker runtime unavailable: {error}");
                None
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        }
    }

    /// A proxy process row as `temps_routes::proxy_route_ack` writes it,
    /// with a heartbeat `age_secs` old.
    async fn proxy_row(
        db: &sea_orm::DatabaseConnection,
        hostname: &str,
        applied_change: i64,
        age_secs: i64,
    ) -> uuid::Uuid {
        let process_id = uuid::Uuid::new_v4();
        db.execute(sea_orm::Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO proxy_route_state (process_id, hostname, pid, applied_change, \
             heartbeat_at) VALUES ($1, $2, 4242, $3, now() - make_interval(secs => $4))",
            [
                process_id.into(),
                hostname.into(),
                applied_change.into(),
                (age_secs as f64).into(),
            ],
        ))
        .await
        .expect("insert proxy_route_state");
        process_id
    }

    async fn set_applied(db: &sea_orm::DatabaseConnection, process_id: uuid::Uuid, change: i64) {
        db.execute(sea_orm::Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE proxy_route_state SET applied_change = $2, heartbeat_at = now() \
             WHERE process_id = $1",
            [process_id.into(), change.into()],
        ))
        .await
        .expect("update proxy_route_state");
    }

    /// No separate proxy process (the single-process install): nothing to
    /// wait for, and the change is still numbered.
    #[tokio::test]
    async fn no_separate_proxy_means_no_wait() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.as_ref();
        let started = tokio::time::Instant::now();
        assert!(wait_for_separate_proxies(db, Duration::from_secs(10)).await);
        assert!(started.elapsed() < Duration::from_secs(2));
        let first = number_route_change(db, Duration::from_secs(5))
            .await
            .expect("numbered");
        let second = number_route_change(db, Duration::from_secs(5))
            .await
            .expect("numbered");
        assert!(second > first);
    }

    /// The reported failure: a separate proxy that has not reloaded since
    /// the replica was retired keeps the retirement waiting until it reports
    /// the change, and a proxy that never does is named when the wait ends.
    #[tokio::test]
    async fn waits_for_a_separate_proxy_to_apply_the_change() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        let change = number_route_change(db.as_ref(), Duration::from_secs(5))
            .await
            .expect("numbered");
        let caught_up = proxy_row(&db, "proxy-a", change - 1, 0).await;

        let waiting = {
            let db = db.clone();
            tokio::spawn(async move {
                wait_for_proxy_processes(db.as_ref(), change, Duration::from_secs(20)).await
            })
        };
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !waiting.is_finished(),
            "must wait while the proxy is behind"
        );
        set_applied(&db, caught_up, change).await;
        assert_eq!(
            waiting.await.expect("wait task"),
            ProxyApplyOutcome::Applied { live: 1 }
        );

        let next = number_route_change(db.as_ref(), Duration::from_secs(5))
            .await
            .expect("numbered");
        let lagging = proxy_row(&db, "proxy-b", change, 0).await;
        set_applied(&db, caught_up, next).await;
        let outcome = wait_for_proxy_processes(db.as_ref(), next, Duration::from_secs(1)).await;
        let ProxyApplyOutcome::TimedOut { lagging: behind } = outcome else {
            panic!("expected a timeout naming the lagging proxy, got {outcome:?}");
        };
        assert_eq!(behind.len(), 1);
        assert_eq!(behind[0].process_id, lagging);
        assert_eq!(behind[0].hostname, "proxy-b");
        assert_eq!(behind[0].applied_change, change);
    }

    /// Numbering the change is bounded too: when the database stalls it
    /// gives up at its budget (and nothing is waited for) instead of holding
    /// the drain.
    ///
    /// The stall is real, not a zero budget: `tokio::time::timeout` polls the
    /// query before its timer, which fires no sooner than the next
    /// millisecond, so a fast database answers within even `Duration::ZERO`.
    /// An open `ALTER SEQUENCE` holds a lock `nextval` waits for until the
    /// transaction ends, so the numbering cannot finish in any budget.
    #[tokio::test]
    async fn numbering_the_change_gives_up_at_its_deadline() {
        use sea_orm::TransactionTrait;

        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.as_ref();
        let blocker = db.begin().await.expect("begin the blocking transaction");
        blocker
            .execute_unprepared("ALTER SEQUENCE route_change_seq INCREMENT BY 1")
            .await
            .expect("lock route_change_seq");

        let budget = Duration::from_millis(300);
        let started = tokio::time::Instant::now();
        assert_eq!(number_route_change(db, budget).await, None);
        assert!(!wait_for_separate_proxies(db, budget).await);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "both gave up near their budget, took {:?}",
            started.elapsed()
        );

        // Released, the same database numbers changes again: the stall, not
        // a broken connection, is what made it give up.
        blocker.rollback().await.expect("release route_change_seq");
        assert!(number_route_change(db, Duration::from_secs(10))
            .await
            .is_some());
    }

    /// A proxy process that stopped heartbeating is not waited for.
    #[tokio::test]
    async fn a_stopped_proxy_is_not_waited_for() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.as_ref();
        let change = number_route_change(db, Duration::from_secs(5))
            .await
            .expect("numbered");
        proxy_row(db, "gone", 0, PROXY_LIVENESS_WINDOW_SECS * 4).await;
        assert_eq!(
            wait_for_proxy_processes(db, change, Duration::from_secs(5)).await,
            ProxyApplyOutcome::Applied { live: 0 }
        );
    }

    #[tokio::test]
    async fn gives_up_when_no_proxy_confirms() {
        let (sender, _keep) = tokio::sync::broadcast::channel(16);
        let queue = temps_queue::BroadcastQueueService::new(sender);
        let started = tokio::time::Instant::now();
        assert!(!reload_and_confirm(&queue, &db(), 2, 3, Duration::from_millis(200)).await);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
