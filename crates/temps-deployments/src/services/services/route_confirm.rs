// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Waiting for the proxy to stop routing to replicas before they are stopped.
//!
//! `deployment_containers` has no NOTIFY trigger, so soft-deleting a replica's
//! row changes nothing in the proxy until its route table is reloaded. Stopping
//! the container before that sends requests to a replica that is gone, so a
//! drain retires rows first, asks for a reload and waits for the proxy to
//! confirm it, and only then stops the container with its grace period.

use std::time::Duration;

use sea_orm::ConnectionTrait;
use temps_core::{ForceRouteReloadJob, Job, JobQueue, QueueError};
use tracing::{debug, warn};

use super::DeploymentService;

/// How long a drain waits for the proxy to confirm it stopped routing to the
/// replicas it retired. Past this the containers are still stopped with their
/// grace period, which covers a reload that was only late.
pub const ROUTE_REMOVAL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

impl DeploymentService {
    /// Ask every proxy to reload its routes now that replicas of `deployment_id`
    /// are out of routing, and wait up to `timeout` for this process's proxy to
    /// confirm. `true` once confirmed; `false` on a timeout or a closed queue.
    pub async fn confirm_routes_reloaded(
        &self,
        environment_id: i32,
        deployment_id: i32,
        timeout: Duration,
    ) -> bool {
        reload_and_confirm(
            self.queue_service.as_ref(),
            self.db.as_ref(),
            environment_id,
            deployment_id,
            timeout,
        )
        .await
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

    #[tokio::test]
    async fn gives_up_when_no_proxy_confirms() {
        let (sender, _keep) = tokio::sync::broadcast::channel(16);
        let queue = temps_queue::BroadcastQueueService::new(sender);
        let started = tokio::time::Instant::now();
        assert!(!reload_and_confirm(&queue, &db(), 2, 3, Duration::from_millis(200)).await);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
