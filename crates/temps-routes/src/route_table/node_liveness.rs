// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Replicas on a worker node that stopped sending heartbeats are passed over.
//!
//! When a worker is lost, its replicas stay in the route table until the
//! failover retires them, minutes later. Until then every request rotated
//! onto one paid the full connect timeout, and passive outlier ejection only
//! took it out of rotation for a while: it was probed again, at another
//! connect timeout, every time the ejection ran out.
//!
//! A node is silent once its heartbeat is older than
//! [`temps_core::node_liveness::NODE_HEARTBEAT_STALE_SECS`], the same rule the
//! health check uses to mark it offline. Each route reload reads the silent
//! nodes and flags their replicas' shared state ([`mark_silent_nodes`]); the
//! request path reads that flag with one relaxed atomic load and never touches
//! the database. [`CachedPeerTable::run_node_liveness_watch`] reloads the
//! routes as soon as the set of silent nodes changes, in either direction, so
//! a node that is back serves again within one poll. The reload also bumps
//! the route generation, so worker proxies get the same view, and runs the
//! internal DNS publisher.

use super::{BackendType, CachedPeerTable, RouteInfo};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QuerySelect};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use temps_core::log_transitions::{FailureLatch, FailureLog};
use temps_entities::nodes;
use tracing::{debug, error, info, warn};

/// How often the watch reads which nodes are silent. One indexed query of
/// the `nodes` table (a few rows) per process; a node that goes silent is
/// passed over at most this long after its heartbeat turns stale.
const LIVENESS_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// Flag every replica of `routes` whose node is in `silent` (sorted), and
/// clear the flag on the others. Replicas of the control plane (`node_id`
/// `None`) are never silent.
pub(super) fn mark_silent_nodes<'a>(routes: impl Iterator<Item = &'a RouteInfo>, silent: &[i32]) {
    for route in routes {
        let BackendType::Upstream { backends, .. } = &route.backend else {
            continue;
        };
        for backend in backends {
            let unreachable = backend
                .node_id
                .is_some_and(|node_id| silent.binary_search(&node_id).is_ok());
            backend.state.set_node_unreachable(unreachable);
        }
    }
}

impl CachedPeerTable {
    /// Worker nodes whose heartbeat is stale, sorted. Empty until this table
    /// has been watching for the stale threshold.
    pub(super) async fn silent_node_ids(&self) -> Result<Vec<i32>, sea_orm::DbErr> {
        let Some(cutoff) = temps_core::node_liveness::stale_heartbeat_cutoff(
            self.watching_since,
            chrono::Utc::now(),
        ) else {
            return Ok(Vec::new());
        };
        let mut ids: Vec<i32> = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .filter(
                Condition::any()
                    .add(nodes::Column::LastHeartbeat.is_null())
                    .add(nodes::Column::LastHeartbeat.lt(cutoff)),
            )
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        ids.sort_unstable();
        Ok(ids)
    }

    /// Record the silent nodes a reload just published.
    pub(super) fn record_silent_nodes(&self, silent: Vec<i32>) {
        *self.silent_nodes.lock() = silent;
    }

    /// Reload the routes whenever a worker node goes silent or comes back.
    /// Runs for the life of the process; a second call returns at once.
    pub async fn run_node_liveness_watch(self: Arc<Self>) {
        if self.liveness_watch_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut interval = tokio::time::interval(LIVENESS_POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let read = FailureLatch::default();
        let reload = FailureLatch::default();
        // The silent set last logged, apart from the one the last successful
        // reload recorded, so a reload that keeps failing does not repeat
        // the transition every poll.
        let mut announced: Vec<i32> = Vec::new();
        loop {
            interval.tick().await;
            let silent = match self.silent_node_ids().await {
                Ok(silent) => {
                    if let Some(failures) = read.record_success() {
                        info!(failures, "Reading node heartbeats for routing works again");
                    }
                    silent
                }
                Err(error) => {
                    match read.record_failure() {
                        FailureLog::Started => warn!(
                            %error,
                            "Could not read node heartbeats; replicas keep the routing the \
                             last reload gave them"
                        ),
                        log if log.should_log() => error!(
                            %error,
                            consecutive = log.consecutive(),
                            "Still cannot read node heartbeats for routing"
                        ),
                        _ => {}
                    }
                    continue;
                }
            };
            let previous = self.silent_nodes.lock().clone();
            if silent == previous {
                continue;
            }
            let gone: Vec<i32> = silent
                .iter()
                .filter(|id| announced.binary_search(id).is_err())
                .copied()
                .collect();
            let back: Vec<i32> = announced
                .iter()
                .filter(|id| silent.binary_search(id).is_err())
                .copied()
                .collect();
            if !gone.is_empty() {
                warn!(
                    nodes = ?gone,
                    "Worker node(s) stopped sending heartbeats; their replicas get no requests \
                     while another replica can serve"
                );
            }
            if !back.is_empty() {
                info!(
                    nodes = ?back,
                    "Worker node(s) are sending heartbeats again; their replicas serve again"
                );
            }
            announced.clone_from(&silent);
            match self.load_routes().await {
                Ok(_) => {
                    reload.record_success();
                }
                // Live in this process; the generation is published by its
                // own retry.
                Err(super::RouteLoadError::GenerationUnpublished { .. }) => {
                    reload.record_success();
                }
                Err(error) => match reload.record_failure() {
                    FailureLog::Started => warn!(
                        %error,
                        "Could not reload routes after a node's heartbeat changed; retrying"
                    ),
                    log if log.should_log() => error!(
                        %error,
                        consecutive = log.consecutive(),
                        "Still cannot reload routes after a node's heartbeat changed"
                    ),
                    _ => debug!(%error, "Route reload after a heartbeat change failed again"),
                },
            }
        }
    }
}
