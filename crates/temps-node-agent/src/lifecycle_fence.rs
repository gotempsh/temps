// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Orders the starts and stops of one service container by when the
//! control plane issued them, not by when they reach this agent.
//!
//! The control plane bounds how long it waits for a start. When that wait
//! times out, it moves on, but the request may still be on its way here,
//! or queued behind other work. If an operator then stops the cluster and
//! the stop lands first, the late start would run the container again
//! under a cluster recorded stopped. Each request carries the control
//! plane's clock at the moment it was issued (`issued_at_ms`): a start
//! issued before the latest stop this agent saw for that container is
//! refused. Both times come from the same clock, so this one's never
//! enters the comparison.
//!
//! Requests from a control plane that sends no `issued_at_ms` are not
//! ordered (a start always runs, a stop records nothing), as before.
//!
//! A start holds its container's lock until Docker has started it, so a
//! stop for that container waits and then stops it, instead of slipping
//! in between the check and the start. Other containers are not held up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Per-container ordering of starts and stops. Bounded by the number of
/// containers this agent was asked to start or stop; an entry is dropped
/// when its container is removed.
#[derive(Debug, Default)]
pub struct LifecycleFence {
    containers: Mutex<HashMap<String, Arc<tokio::sync::Mutex<ContainerOrder>>>>,
}

#[derive(Debug, Default)]
struct ContainerOrder {
    /// The `issued_at_ms` of the latest stop seen for the container.
    latest_stop_ms: Option<i64>,
}

/// A start refused because a later stop was already seen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "refused to start service container '{name}': the start was issued at {start_issued_ms} ms, \
     before a stop issued at {stop_issued_ms} ms that already reached this node"
)]
pub struct StaleStart {
    pub name: String,
    pub start_issued_ms: i64,
    pub stop_issued_ms: i64,
}

/// Held while a start runs: a stop for the same container waits for it.
pub struct StartPermit {
    _order: tokio::sync::OwnedMutexGuard<ContainerOrder>,
}

impl LifecycleFence {
    fn order_of(&self, name: &str) -> Arc<tokio::sync::Mutex<ContainerOrder>> {
        // A poisoned map only means a panic elsewhere while inserting; the
        // map itself is still consistent.
        let mut containers = self
            .containers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        containers.entry(name.to_string()).or_default().clone()
    }

    /// Record a stop of `name` issued at `issued_at_ms`, after any start of
    /// it in progress here has finished.
    pub async fn record_stop(&self, name: &str, issued_at_ms: Option<i64>) {
        let order = self.order_of(name);
        let mut order = order.lock().await;
        if let Some(issued) = issued_at_ms {
            order.latest_stop_ms = Some(order.latest_stop_ms.map_or(issued, |s| s.max(issued)));
        }
    }

    /// Admit a start of `name` issued at `issued_at_ms`, unless a stop
    /// issued after it was already seen. The permit is held until the
    /// container has been started.
    pub async fn admit_start(
        &self,
        name: &str,
        issued_at_ms: Option<i64>,
    ) -> Result<StartPermit, StaleStart> {
        let order = self.order_of(name).lock_owned().await;
        if let (Some(start_issued_ms), Some(stop_issued_ms)) = (issued_at_ms, order.latest_stop_ms)
        {
            if start_issued_ms < stop_issued_ms {
                return Err(StaleStart {
                    name: name.to_string(),
                    start_issued_ms,
                    stop_issued_ms,
                });
            }
        }
        Ok(StartPermit { _order: order })
    }

    /// Forget `name`, once its container is removed.
    pub fn forget(&self, name: &str) {
        let mut containers = self
            .containers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        containers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_start_issued_before_a_seen_stop_is_refused() {
        let fence = LifecycleFence::default();
        fence.record_stop("pg-1", Some(2_000)).await;

        let refused = fence
            .admit_start("pg-1", Some(1_000))
            .await
            .err()
            .expect("an earlier start is refused");
        assert_eq!(
            refused,
            StaleStart {
                name: "pg-1".to_string(),
                start_issued_ms: 1_000,
                stop_issued_ms: 2_000,
            }
        );
        assert!(refused.to_string().contains("pg-1"));

        assert!(fence.admit_start("pg-1", Some(3_000)).await.is_ok());
        assert!(
            fence.admit_start("pg-2", Some(1_000)).await.is_ok(),
            "other containers are not affected"
        );
    }

    #[tokio::test]
    async fn requests_without_an_issue_time_are_not_ordered() {
        let fence = LifecycleFence::default();
        fence.record_stop("pg-1", None).await;
        assert!(fence.admit_start("pg-1", Some(1_000)).await.is_ok());

        fence.record_stop("pg-1", Some(2_000)).await;
        assert!(fence.admit_start("pg-1", None).await.is_ok());
        // An older stop arriving late never lowers the latest one.
        fence.record_stop("pg-1", Some(500)).await;
        assert!(fence.admit_start("pg-1", Some(1_500)).await.is_err());
    }

    #[tokio::test]
    async fn a_stop_waits_for_a_start_in_progress() {
        let fence = Arc::new(LifecycleFence::default());
        let permit = fence.admit_start("pg-1", Some(1_000)).await.unwrap();
        let stopping = tokio::spawn({
            let fence = fence.clone();
            async move { fence.record_stop("pg-1", Some(2_000)).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!stopping.is_finished(), "the stop waits for the start");
        drop(permit);
        stopping.await.unwrap();
        assert!(fence.admit_start("pg-1", Some(1_500)).await.is_err());
    }

    #[tokio::test]
    async fn a_removed_container_is_forgotten() {
        let fence = LifecycleFence::default();
        fence.record_stop("pg-1", Some(2_000)).await;
        fence.forget("pg-1");
        assert!(fence.admit_start("pg-1", Some(1_000)).await.is_ok());
    }

    /// Against a real Docker daemon, through the agent's handlers: a start
    /// the control plane issued before a stop that already reached the node
    /// is refused, and the container stays stopped; a start issued after it
    /// runs.
    #[tokio::test]
    async fn a_late_start_never_runs_a_container_a_later_stop_stopped() {
        use axum::extract::{Path, Query, State};
        use axum::response::IntoResponse;
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, InspectContainerOptions, RemoveContainerOptions,
        };

        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) => docker,
            Err(e) => {
                println!("Docker not available, skipping: {e}");
                return;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker daemon not responding, skipping");
            return;
        }
        let name = format!(
            "temps-fence-it-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        temps_docker_util::pull_image(&docker, temps_docker_util::PullSpec::new("busybox:1.36"))
            .await
            .expect("pull the test image");
        docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                bollard::models::ContainerCreateBody {
                    image: Some("busybox:1.36".to_string()),
                    cmd: Some(vec!["sleep".to_string(), "300".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .expect("create the test container");
        let running = |docker: bollard::Docker, name: String| async move {
            docker
                .inspect_container(&name, None::<InspectContainerOptions>)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.running)
                .unwrap_or(false)
        };
        let state = crate::test_engines::agent_state_with_docker(
            crate::test_engines::service_runtime(),
            crate::test_engines::plugin_builder(),
            docker.clone(),
        );
        let order = |issued_at_ms: i64| {
            Query(crate::service_handlers::LifecycleOrder {
                issued_at_ms: Some(issued_at_ms),
            })
        };

        let stop = crate::service_handlers::stop_service(
            State(state.clone()),
            Path(name.clone()),
            order(2_000),
        )
        .await
        .into_response()
        .status();
        let late = crate::service_handlers::start_service(
            State(state.clone()),
            Path(name.clone()),
            order(1_000),
        )
        .await
        .into_response()
        .status();
        let after_late = running(docker.clone(), name.clone()).await;
        let current = crate::service_handlers::start_service(
            State(state.clone()),
            Path(name.clone()),
            order(3_000),
        )
        .await
        .into_response()
        .status();
        let after_current = running(docker.clone(), name.clone()).await;
        let _ = docker
            .remove_container(
                &name,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        assert_eq!(stop, axum::http::StatusCode::OK);
        assert_eq!(late, axum::http::StatusCode::CONFLICT);
        assert!(!after_late, "the late start did not run the container");
        assert_eq!(current, axum::http::StatusCode::OK);
        assert!(after_current, "a start issued after the stop runs");
    }
}
