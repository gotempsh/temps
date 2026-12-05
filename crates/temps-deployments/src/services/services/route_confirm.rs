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

/// Whether `job` is the proxy's confirmation of the reload asked for
/// `environment_id` and `deployment_id`. Every reload reads the whole route
/// table, but only one asked for after the rows changed proves they are gone.
fn confirms(job: &Job, environment_id: i32, deployment_id: i32) -> bool {
    matches!(
        job,
        Job::RouteTableUpdated(update)
            if update.environment_id == Some(environment_id)
                && update.deployment_id == Some(deployment_id)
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
    // Subscribed before asking, so the confirmation can't be missed.
    let mut receiver = queue.subscribe();
    if let Err(error) = queue
        .send(Job::ForceRouteReload(ForceRouteReloadJob {
            environment_id: Some(environment_id),
            deployment_id: Some(deployment_id),
        }))
        .await
    {
        warn!(
            environment_id,
            deployment_id,
            %error,
            "Could not ask the proxy to reload its routes after retiring replicas"
        );
        return false;
    }
    // A proxy in another process learns through the route NOTIFY channel. The
    // payload is a bound parameter; the channel name is a literal.
    let payload = serde_json::json!({
        "action": "ENVIRONMENT_UPDATE",
        "environment_id": environment_id,
        "project_id": 0,
        "deployment_id": deployment_id,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });
    if let Err(error) = db
        .execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_notify('project_route_change', $1)",
            [payload.to_string().into()],
        ))
        .await
    {
        warn!(
            environment_id,
            deployment_id,
            %error,
            "Could not notify other processes to reload their routes after retiring replicas"
        );
    }
    loop {
        match tokio::time::timeout_at(deadline, receiver.recv()).await {
            Ok(Ok(job)) if confirms(&job, environment_id, deployment_id) => {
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

    fn updated(environment_id: Option<i32>, deployment_id: Option<i32>) -> Job {
        Job::RouteTableUpdated(RouteTableUpdatedJob {
            environment_id,
            deployment_id,
            route_count: 3,
        })
    }

    #[test]
    fn only_the_reload_asked_for_confirms() {
        assert!(confirms(&updated(Some(2), Some(3)), 2, 3));
        assert!(!confirms(&updated(Some(2), Some(4)), 2, 3));
        assert!(!confirms(&updated(None, None), 2, 3));
        assert!(!confirms(
            &Job::ForceRouteReload(ForceRouteReloadJob {
                environment_id: Some(2),
                deployment_id: Some(3),
            }),
            2,
            3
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
                    answering.send(updated(Some(9), Some(9))).await.ok();
                    answering
                        .send(updated(request.environment_id, request.deployment_id))
                        .await
                        .ok();
                    break;
                }
            }
        });
        assert!(reload_and_confirm(queue.as_ref(), &db(), 2, 3, Duration::from_secs(5)).await);
        proxy_task.await.expect("the proxy task finishes");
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
