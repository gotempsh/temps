// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! In-process route reload subscriber.
//!
//! Consumes [`temps_core::Job::ForceRouteReload`] events from the shared
//! in-process broadcast queue and reloads the proxy's route table, then
//! publishes a [`temps_core::Job::RouteTableUpdated`] confirmation.
//!
//! # Why this exists
//!
//! Route reloads were previously driven *only* by PostgreSQL `LISTEN/NOTIFY`
//! (see [`crate::route_table::RouteTableListener`] and
//! [`crate::project_change_listener::ProjectChangeListener`]). That path is
//! fire-and-forget: when a deployment finishes, the deploy job writes
//! `environments.current_deployment_id`, a DB trigger fires `pg_notify`, and a
//! long-lived listener connection is expected to receive it and call
//! `load_routes()`.
//!
//! In a long-lived production process that single listener connection can die
//! silently (idle timeout on a connection pooler, a NAT/load-balancer dropping
//! an idle socket, a failover) in a way that does *not* surface as a `recv()`
//! error — so the reconnect branch never runs and the notification is lost
//! forever. The proxy keeps serving stale routes and newly deployed
//! environments return "deployment not found" until the route table is
//! reloaded by hand.
//!
//! This subscriber closes that gap for the common single-node case (control
//! plane + proxy in one `temps serve` process). The deploy job and the route
//! table share one tokio broadcast channel, so the deploy job can request a
//! reload over a channel that has no database connection in its critical path
//! and therefore cannot wedge between deployments. The deploy pipeline blocks
//! on the resulting `RouteTableUpdated` confirmation, so a deployment is only
//! marked complete once the proxy's in-memory route table actually reflects
//! the new route.
//!
//! The PostgreSQL NOTIFY path is retained unchanged: it is still the mechanism
//! that propagates route changes to *remote* worker nodes, which do not share
//! this in-process queue.

use crate::route_table::CachedPeerTable;
use std::sync::Arc;
use temps_core::{Job, JobQueue, RouteTableUpdatedJob};
use tracing::{debug, error, info, warn};

#[derive(Debug, thiserror::Error)]
enum RouteReloadError {
    #[error("failed to load routes: {0}")]
    Load(String),
    #[error("failed to publish route reload confirmation: {0}")]
    Confirm(#[from] temps_core::QueueError),
}

/// Subscribes to the shared job queue and reloads routes on demand.
pub struct RouteReloadSubscriber {
    peer_table: Arc<CachedPeerTable>,
    queue: Arc<dyn JobQueue>,
    task_handle: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RouteReloadSubscriber {
    /// Create a new subscriber bound to the given route table and queue.
    pub fn new(peer_table: Arc<CachedPeerTable>, queue: Arc<dyn JobQueue>) -> Self {
        Self {
            peer_table,
            queue,
            task_handle: std::sync::Mutex::new(None),
        }
    }

    /// Spawn the background task that listens for `ForceRouteReload` events.
    ///
    /// The task runs until [`Self::shutdown`] is called or the subscriber is
    /// dropped. The caller MUST keep the returned subscriber alive for the
    /// lifetime of the process — its `Drop` aborts the task.
    pub fn start(&self) {
        let mut receiver = self.queue.subscribe_durable("routes");
        let peer_table = self.peer_table.clone();
        let queue = self.queue.clone();

        let handle = tokio::spawn(async move {
            info!("Started in-process route reload subscriber");
            loop {
                match receiver.recv_delivery().await {
                    Ok(delivery) => {
                        let route_request = route_request(&delivery.job);
                        let Some((environment_id, deployment_id, request_id)) = route_request
                        else {
                            if let Some(receipt) = delivery.receipt {
                                if let Err(error) = queue.acknowledge(receipt).await {
                                    error!(error = %error, "Failed to acknowledge obsolete route command");
                                }
                            }
                            continue;
                        };
                        debug!(
                            environment_id = ?environment_id,
                            deployment_id = ?deployment_id,
                            "ForceRouteReload received — reloading route table in-process"
                        );
                        let result = Self::reload_and_confirm(
                            &peer_table,
                            &queue,
                            environment_id,
                            deployment_id,
                            request_id,
                        )
                        .await;
                        if let Some(receipt) = delivery.receipt {
                            let persistence = match result {
                                Ok(()) => queue.acknowledge(receipt).await,
                                Err(error) => {
                                    error!(error = %error, "Route reload command failed; retaining durable delivery");
                                    queue.fail(receipt, error.to_string()).await
                                }
                            };
                            if let Err(error) = persistence {
                                error!(error = %error, "Failed to settle route reload delivery");
                            }
                        }
                    }
                    Err(temps_core::QueueError::ChannelClosed) => {
                        // The queue is gone — the process is shutting down.
                        warn!("Route reload subscriber: queue channel closed, stopping");
                        break;
                    }
                    Err(e) => {
                        // Broadcast receiver lagged: messages were dropped but the
                        // channel is still alive. We may have missed a
                        // ForceRouteReload, so reload defensively — load_routes()
                        // is idempotent and reflects the latest DB state regardless
                        // of how many events we missed.
                        warn!(
                            "Route reload subscriber lagged ({}); reloading defensively",
                            e
                        );
                        if let Err(error) =
                            Self::reload_and_confirm(&peer_table, &queue, None, None, None).await
                        {
                            error!(error = %error, "Defensive route reload failed");
                        }
                    }
                }
            }
        });

        if let Ok(mut guard) = self.task_handle.lock() {
            *guard = Some(handle);
        }
    }

    /// Reload the route table and publish a `RouteTableUpdated` confirmation
    /// carrying the originating environment/deployment so the deploy pipeline
    /// can match it.
    async fn reload_and_confirm(
        peer_table: &CachedPeerTable,
        queue: &Arc<dyn JobQueue>,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        request_id: Option<uuid::Uuid>,
    ) -> Result<(), RouteReloadError> {
        peer_table
            .load_routes()
            .await
            .map_err(|error| RouteReloadError::Load(error.to_string()))?;
        let route_count = peer_table.len();
        debug!(
            route_count,
            environment_id = ?environment_id,
            deployment_id = ?deployment_id,
            "Route table reloaded in-process"
        );
        queue
            .send(confirmation(
                environment_id,
                deployment_id,
                request_id,
                route_count,
            ))
            .await?;
        Ok(())
    }

    /// Stop the background task.
    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.task_handle.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
                info!("Route reload subscriber stopped");
            }
        }
    }
}

/// What a reload request asks for: the environment, deployment and request
/// token its confirmation carries. `None` for a job that asks for no reload.
type RouteRequest = (Option<i32>, Option<i32>, Option<uuid::Uuid>);

fn route_request(job: &Job) -> Option<RouteRequest> {
    match job {
        Job::ForceRouteReload(req) => Some((req.environment_id, req.deployment_id, req.request_id)),
        Job::CustomDomainAdded(_)
        | Job::CustomDomainRemoved(_)
        | Job::CustomRouteAdded(_)
        | Job::CustomRouteRemoved(_) => Some((None, None, None)),
        _ => None,
    }
}

/// The confirmation of a reload, echoing what the request carried so its
/// sender can tell it from a reload that read the table earlier.
fn confirmation(
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
    request_id: Option<uuid::Uuid>,
    route_count: usize,
) -> Job {
    Job::RouteTableUpdated(RouteTableUpdatedJob {
        environment_id,
        deployment_id,
        route_count,
        request_id,
    })
}

impl Drop for RouteReloadSubscriber {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::broadcast;

    /// A broadcast-backed test queue that lets us count `send` calls and drive
    /// the subscriber, mirroring the production `BroadcastQueueService`.
    struct TestQueue {
        tx: broadcast::Sender<Job>,
        route_updates: Arc<AtomicUsize>,
    }

    struct TestReceiver {
        rx: broadcast::Receiver<Job>,
    }

    #[temps_core::async_trait::async_trait]
    impl temps_core::JobReceiver for TestReceiver {
        async fn recv(&mut self) -> Result<Job, temps_core::QueueError> {
            self.rx.recv().await.map_err(|e| match e {
                broadcast::error::RecvError::Closed => temps_core::QueueError::ChannelClosed,
                broadcast::error::RecvError::Lagged(n) => {
                    temps_core::QueueError::ReceiveError(format!("lagged by {n}"))
                }
            })
        }
    }

    #[temps_core::async_trait::async_trait]
    impl JobQueue for TestQueue {
        async fn send(&self, job: Job) -> Result<(), temps_core::QueueError> {
            if matches!(job, Job::RouteTableUpdated(_)) {
                self.route_updates.fetch_add(1, Ordering::SeqCst);
            }
            // Ignore "no receivers" — tests may not always have one attached.
            let _ = self.tx.send(job);
            Ok(())
        }

        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            Box::new(TestReceiver {
                rx: self.tx.subscribe(),
            })
        }
    }

    fn test_peer_table() -> Arc<CachedPeerTable> {
        // Disconnected DB: load_routes() will error, which is fine for the
        // tests below — they assert on subscriber wiring, not on route content.
        // The reload-failure path simply logs and publishes no confirmation.
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        Arc::new(CachedPeerTable::new(db))
    }

    #[test]
    fn test_new_has_no_task() {
        let (tx, _rx) = broadcast::channel(16);
        let queue: Arc<dyn JobQueue> = Arc::new(TestQueue {
            tx,
            route_updates: Arc::new(AtomicUsize::new(0)),
        });
        let sub = RouteReloadSubscriber::new(test_peer_table(), queue);
        assert!(sub.task_handle.lock().unwrap().is_none());
    }

    #[test]
    fn test_shutdown_without_start_is_safe() {
        let (tx, _rx) = broadcast::channel(16);
        let queue: Arc<dyn JobQueue> = Arc::new(TestQueue {
            tx,
            route_updates: Arc::new(AtomicUsize::new(0)),
        });
        let sub = RouteReloadSubscriber::new(test_peer_table(), queue);
        sub.shutdown();
        assert!(sub.task_handle.lock().unwrap().is_none());
    }

    #[test]
    fn a_confirmation_echoes_the_request_token() {
        let token = uuid::Uuid::new_v4();
        let request = Job::ForceRouteReload(temps_core::ForceRouteReloadJob {
            environment_id: Some(7),
            deployment_id: Some(11),
            request_id: Some(token),
        });
        let (environment_id, deployment_id, request_id) =
            route_request(&request).expect("a reload request");
        assert_eq!(request_id, Some(token));
        let Job::RouteTableUpdated(update) =
            confirmation(environment_id, deployment_id, request_id, 3)
        else {
            panic!("expected a confirmation");
        };
        assert_eq!(update.request_id, Some(token));
        assert_eq!(update.environment_id, Some(7));
        assert_eq!(update.deployment_id, Some(11));
    }

    #[tokio::test]
    async fn reload_failure_is_returned_before_confirmation() {
        let (tx, _rx) = broadcast::channel(16);
        let updates = Arc::new(AtomicUsize::new(0));
        let queue: Arc<dyn JobQueue> = Arc::new(TestQueue {
            tx,
            route_updates: updates.clone(),
        });
        let peer_table = Arc::new(CachedPeerTable::new(Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("route query failed".to_string())])
                .into_connection(),
        )));

        let result = RouteReloadSubscriber::reload_and_confirm(
            peer_table.as_ref(),
            &queue,
            Some(7),
            Some(11),
            None,
        )
        .await;

        assert!(matches!(result, Err(RouteReloadError::Load(_))));
        assert_eq!(updates.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_start_registers_task_handle() {
        let (tx, _rx) = broadcast::channel(16);
        let queue: Arc<dyn JobQueue> = Arc::new(TestQueue {
            tx,
            route_updates: Arc::new(AtomicUsize::new(0)),
        });
        let sub = RouteReloadSubscriber::new(test_peer_table(), queue);
        sub.start();
        assert!(
            sub.task_handle.lock().unwrap().is_some(),
            "start() must register a task handle"
        );
        sub.shutdown();
    }

    #[tokio::test]
    async fn test_ignores_unrelated_jobs() {
        // An unrelated job must NOT trigger a reload confirmation.
        let (tx, _rx) = broadcast::channel(16);
        let route_updates = Arc::new(AtomicUsize::new(0));
        let queue: Arc<dyn JobQueue> = Arc::new(TestQueue {
            tx,
            route_updates: route_updates.clone(),
        });
        let sub = RouteReloadSubscriber::new(test_peer_table(), queue.clone());
        sub.start();

        // Publish an unrelated job and give the task a moment to observe it.
        queue
            .send(Job::CustomDomainAdded("example.com".to_string()))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(
            route_updates.load(Ordering::SeqCst),
            0,
            "unrelated jobs must not produce a RouteTableUpdated"
        );
        sub.shutdown();
    }
}
