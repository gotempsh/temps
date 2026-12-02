// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Node health helpers the heartbeat and node-list handlers read: resolving the
//! offline alarm when a worker recovers, and the control plane's own cached
//! host metrics.

use temps_monitoring::alarm_service::{AlarmService, AlarmType};

/// Notify operators that a worker node came back online (ADR-020 / monitoring).
///
/// Called from the heartbeat handler when a node transitions offline->active
/// (the `was_offline` signal). Closes what the outage raised: the offline
/// alarm, and the failover alarm when the outage lasted long enough for one.
/// Sends one Info-priority notification per alarm through the shared
/// notification pipeline — the recovery counterpart to
/// [`notify_nodes_offline`]. Best-effort: failures are logged, never fatal.
pub async fn notify_node_recovered(
    node_id: i32,
    node_name: &str,
    alarm_service: &std::sync::Arc<AlarmService>,
) {
    for alarm_type in [AlarmType::NodeOffline, AlarmType::NodeFailover] {
        match alarm_service.resolve_node_alarms(node_id, alarm_type).await {
            Ok(resolved) => tracing::info!(
                node_id,
                node_name = %node_name,
                alarm = alarm_type.as_str(),
                count = resolved.len(),
                "Node recovered; resolved its open alarms"
            ),
            Err(e) => tracing::error!(
                node_id,
                node_name = %node_name,
                alarm = alarm_type.as_str(),
                "Failed to resolve a recovered node's alarms: {}",
                e
            ),
        }
    }
}

/// A control-plane host-metrics sample: the capacity JSON + when it was taken.
type CpSample = (serde_json::Value, chrono::DateTime<chrono::Utc>);

static CONTROL_PLANE_METRICS: std::sync::OnceLock<std::sync::RwLock<Option<CpSample>>> =
    std::sync::OnceLock::new();

fn control_plane_metrics_cell() -> &'static std::sync::RwLock<Option<CpSample>> {
    CONTROL_PLANE_METRICS.get_or_init(|| std::sync::RwLock::new(None))
}

/// Latest control-plane host metrics (capacity JSON + sample time), or `None`
/// until the first refresh. Read by the synthetic control-plane node response.
pub fn latest_control_plane_metrics() -> Option<CpSample> {
    control_plane_metrics_cell()
        .read()
        .ok()
        .and_then(|g| g.clone())
}

/// Sample the control plane's own host CPU/memory/disk (sysinfo) and cache it in
/// the same shape worker heartbeats use. Cheap; called from the 60s health loop
/// so the control-plane node shows live metrics like any worker.
pub fn refresh_control_plane_metrics() {
    use sysinfo::{Disks, System};

    let mut sys = match System::new() {
        Ok(sys) => sys,
        Err(error) => {
            tracing::warn!(%error, "Could not read control-plane host metrics; keeping the last sample");
            return;
        }
    };
    sys.refresh_cpu_all();
    sys.refresh_memory();

    let cpu_percent = sys.global_cpu_usage() as f64;
    let memory_used_bytes = sys.used_memory();
    let memory_total_bytes = sys.total_memory();
    // Root mount only, to avoid double-counting overlapping mounts (matches the
    // agent's collect_system_metrics).
    let (disk_used, disk_total) = Disks::new_with_refreshed_list()
        .inspect_err(|error| {
            tracing::warn!(%error, "Could not list mounted disks; reporting 0 disk space");
        })
        .ok()
        .and_then(|disks| {
            disks
                .iter()
                .find(|d| d.mount_point() == std::path::Path::new("/"))
                .map(|d| (d.total_space() - d.available_space(), d.total_space()))
        })
        .unwrap_or((0, 0));

    let capacity = serde_json::json!({
        "cpu_percent": cpu_percent,
        "memory_used_bytes": memory_used_bytes,
        "memory_total_bytes": memory_total_bytes,
        "disk_used_bytes": disk_used,
        "disk_total_bytes": disk_total,
        // What the scheduler needs to enforce CPU reservations on node 0,
        // as the agent's heartbeat reports it for a worker.
        "cpu_cores": sys.cpus().len(),
    });

    if let Ok(mut g) = control_plane_metrics_cell().write() {
        *g = Some((capacity, chrono::Utc::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;

    struct NoNotifications;

    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for NoNotifications {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
        }
    }

    struct NoQueue;

    #[async_trait::async_trait]
    impl temps_core::JobQueue for NoQueue {
        async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed for these tests")
        }
    }

    /// The failover an outage caused ends with the outage: left firing, it
    /// stayed on the dashboard as a critical problem for good.
    #[tokio::test]
    async fn a_recovered_node_closes_its_offline_and_failover_alarms() {
        let none = Vec::<temps_entities::alarms::Model>::new();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([none.clone(), none])
                .into_connection(),
        );
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoNotifications),
            Arc::new(NoQueue),
        ));
        notify_node_recovered(7, "worker", &alarms).await;
        drop(alarms);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(sql.contains("node_offline"), "{sql}");
        assert!(sql.contains("node_failover"), "{sql}");
        assert!(sql.contains("\"7\""), "bound to this node: {sql}");
    }

    #[test]
    fn test_refresh_control_plane_metrics_populates_cache() {
        refresh_control_plane_metrics();
        let (cap, _sampled_at) =
            latest_control_plane_metrics().expect("a sample should be cached after refresh");
        for key in [
            "cpu_percent",
            "memory_used_bytes",
            "memory_total_bytes",
            "disk_used_bytes",
            "disk_total_bytes",
        ] {
            assert!(cap.get(key).is_some(), "CP capacity missing key '{key}'");
        }
        // Any real host has non-zero total memory — confirms sysinfo sampled.
        assert!(
            cap.get("memory_total_bytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                > 0
        );
    }
}
