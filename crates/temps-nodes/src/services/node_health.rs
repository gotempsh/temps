// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Node health helpers the heartbeat and node-list handlers and the health
//! loop use: closing a worker's outage alarms when it recovers, and the control
//! plane's own cached host metrics.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_entities::{alarms, nodes};
use temps_monitoring::alarm_service::{AlarmService, AlarmType};

use crate::services::node_service::node_is_unreachable;

/// Most alarms one recovery pass closes. Each sends a notification, so a
/// backlog (the first pass after an upgrade) is worked off over several.
const MAX_CLOSED_PER_PASS: usize = 20;

/// What an outage of a node raises, and what closes when it ends.
const OUTAGE_ALARMS: [AlarmType; 2] = [AlarmType::NodeOffline, AlarmType::NodeFailover];

/// Notify operators that a worker node came back online (ADR-020 / monitoring).
///
/// Called from the heartbeat handler when a node transitions offline->active
/// (the `was_offline` signal). Closes what the outage raised: the offline
/// alarm, and the failover alarm when the outage lasted long enough for one.
/// Sends one Info-priority notification per alarm through the shared
/// notification pipeline — the recovery counterpart to
/// [`notify_nodes_offline`]. Best-effort: failures are logged, never fatal, and
/// [`close_recovered_node_alarms`] closes on a later tick what this missed.
pub async fn notify_node_recovered(
    node_id: i32,
    node_name: &str,
    alarm_service: &std::sync::Arc<AlarmService>,
) {
    for alarm_type in OUTAGE_ALARMS {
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

/// Close the open outage alarms of nodes that are back or were removed.
/// An environment's alarm that it could not fail over off the node closes
/// when the node is back, not when it is removed.
///
/// Run by [`spawn_node_alarm_recovery`], judging each open alarm against the
/// node as it is now, so an alarm whose [`notify_node_recovered`] was missed (a
/// restart, a failed write, an alarm raised before that code existed) does not
/// stay open for good. Closes at most [`MAX_CLOSED_PER_PASS`], oldest first.
/// Whichever of the two closes an alarm sends its recovery notification; the
/// other finds it closed. Best-effort: failures are logged and the next tick
/// retries.
pub async fn close_recovered_node_alarms(
    db: &DatabaseConnection,
    alarm_service: &std::sync::Arc<AlarmService>,
) {
    let mut open = Vec::new();
    for alarm_type in OUTAGE_ALARMS {
        match alarm_service.open_node_alarms(alarm_type).await {
            Ok(alarms) => open.push((alarm_type, alarms)),
            Err(e) => tracing::error!(
                alarm = alarm_type.as_str(),
                "Failed to read open node alarms: {}",
                e
            ),
        }
    }
    let alarmed: HashSet<i32> = open
        .iter()
        .flat_map(|(_, alarms)| alarms)
        .filter_map(alarm_node_id)
        .collect();
    if alarmed.is_empty() {
        return;
    }
    let nodes: HashMap<i32, nodes::Model> = match nodes::Entity::find()
        .filter(nodes::Column::Id.is_in(alarmed))
        .all(db)
        .await
    {
        Ok(nodes) => nodes.into_iter().map(|node| (node.id, node)).collect(),
        Err(e) => {
            tracing::error!("Failed to read the nodes of open node alarms: {}", e);
            return;
        }
    };

    let now = Utc::now();
    let mut budget = MAX_CLOSED_PER_PASS;
    for (alarm_type, alarms) in open {
        let mut ended: Vec<alarms::Model> = alarms
            .into_iter()
            .filter(|alarm| {
                alarm_node_id(alarm).is_some_and(|node_id| {
                    let node = nodes.get(&node_id);
                    // An environment that could not fail over off a node is
                    // still down when the node is removed; only the node
                    // coming back (or the environment deploying, which closes
                    // it elsewhere) ends it.
                    (alarm.project_id.is_none() || node.is_some()) && outage_ended(alarm, node, now)
                })
            })
            .collect();
        ended.sort_by_key(|alarm| alarm.id);
        ended.truncate(budget);
        budget -= ended.len();
        if ended.is_empty() {
            continue;
        }
        match alarm_service.resolve_open_alarms(ended, alarm_type).await {
            // The recovering heartbeat closed them first.
            Ok(closed) if closed.is_empty() => {}
            Ok(closed) => tracing::info!(
                alarm = alarm_type.as_str(),
                alarm_ids = ?closed,
                "Closed alarms of nodes that recovered or were removed"
            ),
            Err(e) => tracing::error!(
                alarm = alarm_type.as_str(),
                "Failed to close alarms of nodes that recovered or were removed: {}",
                e
            ),
        }
    }
}

/// Run [`close_recovered_node_alarms`] every `every`, in a task of its own: a
/// slow notification provider must not delay the health check's offline
/// detection and failover. One pass at a time, and a pass that overruns the
/// interval is followed by a full interval, not by the ticks it missed.
pub fn spawn_node_alarm_recovery(
    db: std::sync::Arc<DatabaseConnection>,
    alarm_service: std::sync::Arc<AlarmService>,
    every: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            close_recovered_node_alarms(db.as_ref(), &alarm_service).await;
        }
    })
}

/// The node an outage alarm is about.
fn alarm_node_id(alarm: &alarms::Model) -> Option<i32> {
    i32::try_from(alarm.metadata.as_ref()?.get("node_id")?.as_i64()?).ok()
}

/// Whether the outage `alarm` was raised for is over, given the node's row now
/// (`None`: it was removed).
///
/// The node must have sent a heartbeat after the alarm fired. Its status alone
/// is not enough: a node going offline while this runs still reads as active, and
/// the alarm raised for that outage must stay.
fn outage_ended(alarm: &alarms::Model, node: Option<&nodes::Model>, now: DateTime<Utc>) -> bool {
    let Some(node) = node else {
        return true;
    };
    node.status != "offline"
        && !node_is_unreachable(node, now)
        && node
            .last_heartbeat
            .is_some_and(|heartbeat| heartbeat > alarm.fired_at)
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

    fn node(id: i32, status: &str, heartbeat_age_secs: Option<i64>) -> nodes::Model {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "worker",
            "token_hash": "unused",
            "address": "https://10.100.0.9:3100",
            "private_address": "10.100.0.9",
            "role": "worker",
            "status": status,
            "labels": {},
            "capacity": {},
            "last_heartbeat": heartbeat_age_secs.map(seconds_ago),
            "dns_resolver_consecutive_failures": 0,
            "public_ingress_enabled": false,
            "public_ingress_unsupported_reasons": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        }))
        .expect("test node")
    }

    fn seconds_ago(secs: i64) -> DateTime<Utc> {
        Utc::now() - chrono::Duration::seconds(secs)
    }

    fn outage_alarm(
        id: i32,
        alarm_type: AlarmType,
        node_id: i32,
        fired_secs_ago: i64,
    ) -> alarms::Model {
        let fired_at = seconds_ago(fired_secs_ago);
        alarms::Model {
            id,
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: alarm_type.as_str().to_string(),
            severity: "critical".to_string(),
            status: "firing".to_string(),
            title: "Worker node 'worker' is offline".to_string(),
            message: None,
            metadata: Some(serde_json::json!({ "node_id": node_id, "node_name": "worker" })),
            fired_at,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: fired_at,
            updated_at: fired_at,
        }
    }

    /// The rows an `UPDATE ... RETURNING id` closes.
    fn closed_ids(ids: &[i32]) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        ids.iter()
            .map(|id| std::collections::BTreeMap::from([("id", sea_orm::Value::from(*id))]))
            .collect()
    }

    /// Runs one sweep against `mock` and returns the SQL.
    async fn swept(mock: MockDatabase) -> String {
        let db = Arc::new(mock.into_connection());
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoNotifications),
            Arc::new(NoQueue),
        ));
        close_recovered_node_alarms(db.as_ref(), &alarms).await;
        drop(alarms);
        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        format!("{log:?}")
    }

    /// Whatever raised the alarm and whoever missed the recovery: a node that
    /// is back, or gone for good, has no outage.
    #[tokio::test]
    async fn a_tick_closes_the_alarms_of_recovered_and_removed_nodes_only() {
        let day = 24 * 60 * 60;
        let sql = swept(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    vec![
                        outage_alarm(1, AlarmType::NodeOffline, 7, day),
                        outage_alarm(2, AlarmType::NodeOffline, 8, day),
                    ],
                    // Several for one node, as a repeatedly failing failover
                    // raised them; one on an offline node; one on a removed one.
                    vec![
                        outage_alarm(3, AlarmType::NodeFailover, 7, day),
                        outage_alarm(4, AlarmType::NodeFailover, 7, day - 600),
                        outage_alarm(5, AlarmType::NodeFailover, 8, day),
                        outage_alarm(6, AlarmType::NodeFailover, 9, day),
                    ],
                ])
                .append_query_results([vec![
                    node(7, "active", Some(10)),
                    node(8, "offline", Some(day)),
                ]])
                .append_query_results([closed_ids(&[1]), closed_ids(&[3, 4, 6])]),
        )
        .await;
        assert!(sql.contains("WHERE id IN (1) "), "{sql}");
        assert!(sql.contains("WHERE id IN (3, 4, 6) "), "{sql}");
        // Alarms of two types and one query for all their nodes.
        assert_eq!(sql.matches("FROM \\\"nodes\\\"").count(), 1, "{sql}");
    }

    /// An environment's "can't fail over" alarm closes with its node's
    /// recovery, and stays while the node it is pinned to is removed.
    #[tokio::test]
    async fn an_environments_failover_alarm_closes_when_its_node_is_back_not_when_removed() {
        let day = 24 * 60 * 60;
        let environment_alarm = |id, node_id| alarms::Model {
            project_id: Some(3),
            environment_id: Some(7),
            deployment_id: Some(41),
            ..outage_alarm(id, AlarmType::NodeFailover, node_id, day)
        };
        let sql = swept(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    vec![],
                    vec![environment_alarm(5, 7), environment_alarm(6, 9)],
                ])
                .append_query_results([vec![node(7, "active", Some(10))]])
                .append_query_results([closed_ids(&[5])]),
        )
        .await;
        assert!(sql.contains("WHERE id IN (5) "), "{sql}");
        assert!(
            !sql.contains("WHERE id IN (5, 6)") && !sql.contains("WHERE id IN (6)"),
            "the removed node's environment stays down: {sql}"
        );
        assert!(
            sql.contains("metadata->>'node_id' IS NOT NULL"),
            "environment alarms are read too: {sql}"
        );
        assert!(!sql.contains("\\\"project_id\\\" IS NULL"), "{sql}");
    }

    #[tokio::test]
    async fn without_open_outage_alarms_the_nodes_are_not_read() {
        let none = Vec::<alarms::Model>::new();
        let sql = swept(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([none.clone(), none]),
        )
        .await;
        assert!(!sql.contains("FROM \\\"nodes\\\""), "{sql}");
        assert!(!sql.contains("UPDATE"), "{sql}");
    }

    #[tokio::test]
    async fn one_pass_closes_a_bounded_number_of_alarms_oldest_first() {
        let max = i32::try_from(MAX_CLOSED_PER_PASS).expect("fits");
        let ids = |range: std::ops::RangeInclusive<i32>| range.collect::<Vec<_>>();
        // Newest first as read; three more of the other type than the budget.
        let offline = ids(1..=max - 3);
        let failover = ids(100..=110);
        let sql = swept(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    offline
                        .iter()
                        .rev()
                        .map(|id| outage_alarm(*id, AlarmType::NodeOffline, 7, 600))
                        .collect::<Vec<_>>(),
                    failover
                        .iter()
                        .rev()
                        .map(|id| outage_alarm(*id, AlarmType::NodeFailover, 7, 600))
                        .collect(),
                ])
                .append_query_results([vec![node(7, "active", Some(10))]])
                .append_query_results([closed_ids(&offline), closed_ids(&[100, 101, 102])]),
        )
        .await;
        assert!(sql.contains("WHERE id IN (100, 101, 102) "), "{sql}");
    }

    /// Never answers, as a provider that hangs.
    #[derive(Default)]
    struct HangingNotifications {
        sends: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for HangingNotifications {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending().await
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
            Ok(true)
        }
    }

    /// The caller (the health check's start-up) goes on while a recovery
    /// notification hangs, and no second pass starts beside the first.
    #[tokio::test]
    async fn a_hanging_notification_holds_only_the_recovery_task() {
        let pass = || {
            [
                vec![outage_alarm(1, AlarmType::NodeOffline, 7, 600)],
                vec![],
            ]
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(pass())
                .append_query_results([vec![node(7, "active", Some(10))]])
                .append_query_results([closed_ids(&[1])])
                .append_query_results(pass())
                .append_query_results([vec![node(7, "active", Some(10))]])
                .append_query_results([closed_ids(&[1])])
                .into_connection(),
        );
        let notifications = Arc::new(HangingNotifications::default());
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            notifications.clone(),
            Arc::new(NoQueue),
        ));
        let every = std::time::Duration::from_millis(10);
        let task = spawn_node_alarm_recovery(db, alarms, every);

        let sent = || {
            notifications
                .sends
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sent() == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(every).await;
        }
        tokio::time::sleep(every * 10).await;
        assert_eq!(sent(), 1);
        assert!(!task.is_finished());
        task.abort();
    }

    /// Not being able to read the nodes is not the same as none existing.
    #[tokio::test]
    async fn a_failed_node_read_closes_nothing() {
        let sql = swept(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    vec![outage_alarm(1, AlarmType::NodeOffline, 7, 600)],
                    vec![],
                ])
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())]),
        )
        .await;
        assert!(sql.contains("FROM \\\"nodes\\\""), "{sql}");
        assert!(!sql.contains("UPDATE"), "{sql}");
    }

    /// One type's alarms not being readable does not keep the other's open.
    #[tokio::test]
    async fn a_failed_alarm_read_does_not_hold_back_the_other_type() {
        let sql = swept(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
                .append_query_results([vec![outage_alarm(3, AlarmType::NodeFailover, 7, 600)]])
                .append_query_results([vec![node(7, "active", Some(10))]])
                .append_query_results([closed_ids(&[3])]),
        )
        .await;
        assert!(sql.contains("WHERE id IN (3) "), "{sql}");
    }

    #[tokio::test]
    async fn an_alarm_that_names_no_node_is_left_alone() {
        let mut alarm = outage_alarm(1, AlarmType::NodeOffline, 7, 600);
        alarm.metadata = None;
        let sql = swept(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![alarm], vec![]]),
        )
        .await;
        assert!(!sql.contains("UPDATE"), "{sql}");
    }

    #[test]
    fn an_outage_ends_with_a_heartbeat_sent_after_its_alarm() {
        let now = Utc::now();
        let alarm = outage_alarm(1, AlarmType::NodeOffline, 7, 60);
        let ended =
            |status, heartbeat| outage_ended(&alarm, Some(&node(7, status, heartbeat)), now);

        assert!(ended("active", Some(10)));
        // Back inside the drain it was in: its outage is over all the same.
        assert!(ended("draining", Some(10)));
        assert!(ended("drained", Some(10)));
        // The alarm a concurrent tick just raised: the row read here still
        // says active, its heartbeat is older than the alarm.
        assert!(!ended("active", Some(80)));
        assert!(!ended("active", None));
        assert!(!ended("offline", Some(10)));

        // It came back once, but nothing is known about it now.
        let old_alarm = outage_alarm(1, AlarmType::NodeOffline, 7, 3600);
        assert!(!outage_ended(
            &old_alarm,
            Some(&node(7, "active", Some(600))),
            now
        ));
        assert!(outage_ended(&alarm, None, now));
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
