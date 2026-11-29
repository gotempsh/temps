// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Automatic resolution of container alarms whose condition has cleared.
//!
//! Restart, OOM and crash alarms are raised by the container health monitor
//! from a single observation (a restart count that grew, a container that
//! exited). Nothing used to move them out of `firing`, so they stayed active
//! long after the container had been running cleanly again, or after the
//! container had been replaced by a newer deployment. The monitor now calls
//! [`AlarmService::resolve_cleared_container_alarms`] once a container has
//! been stable for a while (or its CPU/memory is back under threshold), and
//! [`AlarmService::resolve_alarms_of_removed_containers`] periodically for
//! containers that no longer exist.
//!
//! Every alarm resolved here records why in its metadata
//! (`resolution: "condition_cleared" | "container_removed"` plus a
//! human-readable `resolution_detail`), so the UI and API can tell an
//! automatic recovery from an operator's manual resolve.

use std::collections::HashMap;

use chrono::Utc;
use sea_orm::{DatabaseBackend, FromQueryResult, Statement, Value};
use temps_core::jobs::AlarmResolvedJob;
use temps_core::notifications::{NotificationData, NotificationPriority, NotificationType};
use temps_core::Job;
use temps_entities::alarms;
use tracing::{error, info};

use super::{AlarmError, AlarmService, AlarmType};

/// Alarms about a container's lifecycle: they clear once it has run without
/// restarting or exiting for the monitor's stability window.
pub const CONTAINER_LIFECYCLE_ALARM_TYPES: [AlarmType; 3] = [
    AlarmType::ContainerRestart,
    AlarmType::ContainerOomKilled,
    AlarmType::ContainerCrash,
];

/// Alarms about a container's resource usage: they clear once usage is back
/// under the threshold for as many consecutive checks as it took to fire.
pub const CONTAINER_RESOURCE_ALARM_TYPES: [AlarmType; 2] =
    [AlarmType::HighCpu, AlarmType::HighMemory];

/// Upper bound on alarms one removed-container sweep resolves, so a large
/// upgrade-time backlog is worked off over a few sweeps instead of one
/// statement and one burst of jobs.
pub const MAX_REMOVED_CONTAINER_ALARMS_PER_SWEEP: u64 = 500;

/// `metadata.resolution` for an alarm whose condition went back to normal.
const CONDITION_CLEARED: &str = "condition_cleared";
/// `metadata.resolution` for an alarm whose container no longer exists.
const CONTAINER_REMOVED: &str = "container_removed";

/// `$first, $first+1, ...` placeholders for `alarm_types`, with their values.
fn alarm_type_placeholders(alarm_types: &[AlarmType], first: usize) -> (String, Vec<Value>) {
    let placeholders = (0..alarm_types.len())
        .map(|offset| format!("${}", first + offset))
        .collect::<Vec<_>>()
        .join(", ");
    let values = alarm_types
        .iter()
        .map(|alarm_type| Value::from(alarm_type.as_str()))
        .collect();
    (placeholders, values)
}

/// `SET` clause marking an alarm resolved now, with `metadata.resolution`
/// set to `$1` and `metadata.resolution_detail` to `$2`. A stored `metadata`
/// that is not a JSON object (absent, or a bare `null`) starts from `{}`.
const RESOLVE_WITH_REASON: &str = "status = 'resolved', \
     resolved_at = clock_timestamp(), \
     updated_at = clock_timestamp(), \
     metadata = (CASE WHEN jsonb_typeof(metadata) = 'object' THEN metadata ELSE '{}'::jsonb END) \
         || jsonb_build_object('resolution', $1::text, 'resolution_detail', $2::text)";

impl AlarmService {
    /// Resolve the open (firing or acknowledged) alarms of `alarm_types` for
    /// one container because the condition that raised them has cleared.
    ///
    /// One guarded `UPDATE … RETURNING`, so a concurrent manual resolve
    /// cannot double-transition a row. Emits an `AlarmResolved` job per alarm
    /// and sends one recovery notification for the container (the alarm's
    /// own "Resolved:" message when only one cleared), never one per alarm:
    /// a container that crash-looped for an hour must not answer with dozens
    /// of messages when it recovers. `detail` is stored as
    /// `metadata.resolution_detail` and shown in the notification.
    pub async fn resolve_cleared_container_alarms(
        &self,
        container_id: i32,
        alarm_types: &[AlarmType],
        detail: &str,
    ) -> Result<Vec<i32>, AlarmError> {
        if alarm_types.is_empty() {
            return Ok(Vec::new());
        }
        let (type_list, type_values) = alarm_type_placeholders(alarm_types, 4);
        let sql = format!(
            "UPDATE alarms SET {RESOLVE_WITH_REASON} \
             WHERE container_id = $3 \
               AND status IN ('firing', 'acknowledged') \
               AND alarm_type IN ({type_list}) \
             RETURNING *"
        );
        let mut values: Vec<Value> =
            vec![CONDITION_CLEARED.into(), detail.into(), container_id.into()];
        values.extend(type_values);

        let mut resolved = alarms::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            values,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|e| AlarmError::Database {
            operation: format!(
                "resolve cleared alarms {:?} of container {container_id}",
                alarm_types
                    .iter()
                    .map(AlarmType::as_str)
                    .collect::<Vec<_>>()
            ),
            reason: e.to_string(),
        })?;
        if resolved.is_empty() {
            return Ok(Vec::new());
        }
        resolved.sort_by_key(|alarm| alarm.id);

        info!(
            container_id,
            resolved = resolved.len(),
            detail,
            "Resolved container alarms whose condition cleared"
        );
        self.emit_resolved_jobs(&resolved).await;
        self.send_container_recovery_notification(container_id, &resolved, detail)
            .await;
        Ok(resolved.into_iter().map(|alarm| alarm.id).collect())
    }

    /// Resolve open container alarms (lifecycle and resource) whose container
    /// is gone: soft-deleted when a newer deployment replaced it, or removed
    /// outright (the foreign key then cleared `container_id`). Nothing can
    /// clear such an alarm any more, and it would otherwise count as an
    /// active problem forever.
    ///
    /// Bounded to [`MAX_REMOVED_CONTAINER_ALARMS_PER_SWEEP`] alarms per call.
    /// Emits `AlarmResolved` jobs but no notifications: a replaced container
    /// did not recover, it was retired.
    pub async fn resolve_alarms_of_removed_containers(&self) -> Result<Vec<i32>, AlarmError> {
        let alarm_types: Vec<AlarmType> = CONTAINER_LIFECYCLE_ALARM_TYPES
            .iter()
            .chain(CONTAINER_RESOURCE_ALARM_TYPES.iter())
            .copied()
            .collect();
        let (type_list, type_values) = alarm_type_placeholders(&alarm_types, 4);
        let sql = format!(
            "UPDATE alarms SET {RESOLVE_WITH_REASON} \
             WHERE id IN ( \
                 SELECT a.id FROM alarms a \
                 LEFT JOIN deployment_containers c ON c.id = a.container_id \
                 WHERE a.status IN ('firing', 'acknowledged') \
                   AND a.alarm_type IN ({type_list}) \
                   AND (a.container_id IS NULL OR c.id IS NULL OR c.deleted_at IS NOT NULL) \
                 ORDER BY a.id \
                 LIMIT $3) \
               AND status IN ('firing', 'acknowledged') \
             RETURNING *"
        );
        let limit = i64::try_from(MAX_REMOVED_CONTAINER_ALARMS_PER_SWEEP).unwrap_or(i64::MAX);
        let mut values: Vec<Value> = vec![
            CONTAINER_REMOVED.into(),
            "The container this alarm was about no longer exists.".into(),
            limit.into(),
        ];
        values.extend(type_values);

        let mut resolved = alarms::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            values,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|e| AlarmError::Database {
            operation: "resolve open alarms of removed containers".to_string(),
            reason: e.to_string(),
        })?;
        if resolved.is_empty() {
            return Ok(Vec::new());
        }
        resolved.sort_by_key(|alarm| alarm.id);

        info!(
            resolved = resolved.len(),
            "Resolved open alarms of containers that no longer exist"
        );
        self.emit_resolved_jobs(&resolved).await;
        Ok(resolved.into_iter().map(|alarm| alarm.id).collect())
    }

    /// One `AlarmResolved` job per alarm; a queue failure is logged and never
    /// fails the caller, whose write has already committed.
    async fn emit_resolved_jobs(&self, resolved: &[alarms::Model]) {
        for alarm in resolved {
            let job = Job::AlarmResolved(AlarmResolvedJob {
                alarm_id: alarm.id,
                project_id: alarm.project_id,
                environment_id: alarm.environment_id,
                deployment_id: alarm.deployment_id,
                alarm_type: alarm.alarm_type.clone(),
                title: alarm.title.clone(),
            });
            if let Err(e) = self.job_queue.send(job).await {
                error!(
                    alarm_id = alarm.id,
                    "Failed to emit AlarmResolved job for auto-resolved alarm: {e}"
                );
            }
        }
    }

    /// One recovery notification for a container whose alarms cleared.
    async fn send_container_recovery_notification(
        &self,
        container_id: i32,
        resolved: &[alarms::Model],
        detail: &str,
    ) {
        let [first, ..] = resolved else {
            return;
        };
        if resolved.len() == 1 {
            self.send_resolved_notification(first).await;
            return;
        }
        let container_name = first
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("container_name"))
            .and_then(|name| name.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("container {container_id}"));
        let mut by_type: HashMap<&str, usize> = HashMap::new();
        for alarm in resolved {
            *by_type.entry(alarm.alarm_type.as_str()).or_default() += 1;
        }
        let mut counts: Vec<String> = by_type
            .into_iter()
            .map(|(alarm_type, count)| format!("{count} {alarm_type}"))
            .collect();
        counts.sort();

        let mut metadata = self
            .build_notification_metadata(first.project_id, first.service_id, first.environment_id)
            .await;
        metadata.insert("status".to_string(), "resolved".to_string());
        metadata.insert("container".to_string(), container_name.clone());

        let notification = NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: format!(
                "Resolved: {} alarms for container '{container_name}'",
                resolved.len()
            ),
            message: format!("{detail}\nResolved: {}.", counts.join(", ")),
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: false,
        };
        if let Err(e) = self
            .notification_service
            .send_notification(notification)
            .await
        {
            error!(
                container_id,
                "Failed to send recovery notification for container alarms: {e}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::alarm_db;
    use super::*;
    use chrono::Duration;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::deployment_containers;

    #[test]
    fn placeholders_are_numbered_from_the_first_free_parameter() {
        let (list, values) = alarm_type_placeholders(&CONTAINER_LIFECYCLE_ALARM_TYPES, 4);
        assert_eq!(list, "$4, $5, $6");
        assert_eq!(values.len(), 3);
    }

    #[tokio::test]
    async fn cleared_container_alarms_resolve_with_their_reason_and_one_notification() {
        let Some(fx) = alarm_db("cleared_container_alarms_resolve").await else {
            return;
        };
        let container = fx.container("web").await;
        let other = fx.container("worker").await;
        let fired = Utc::now() - Duration::hours(3);
        let restart = fx
            .alarm(Some(container.id), "container_restart", "firing", fired)
            .await;
        let oom = fx
            .alarm(
                Some(container.id),
                "container_oom_killed",
                "acknowledged",
                fired,
            )
            .await;
        // Not a lifecycle alarm: left for the resource path.
        let cpu = fx
            .alarm(Some(container.id), "high_cpu", "firing", fired)
            .await;
        // Another container's alarm is untouched.
        let other_restart = fx
            .alarm(Some(other.id), "container_restart", "firing", fired)
            .await;
        // Already resolved: not re-resolved, no second job.
        let old = fx
            .alarm(Some(container.id), "container_crash", "resolved", fired)
            .await;

        let resolved = fx
            .service
            .resolve_cleared_container_alarms(
                container.id,
                &CONTAINER_LIFECYCLE_ALARM_TYPES,
                "Running for 10 minutes without a restart.",
            )
            .await
            .unwrap();

        assert_eq!(resolved, vec![restart.id, oom.id]);
        for id in [restart.id, oom.id] {
            let alarm = fx.reload(id).await;
            assert_eq!(alarm.status, "resolved");
            assert!(alarm.resolved_at.is_some());
            let metadata = alarm.metadata.unwrap();
            assert_eq!(metadata["resolution"], "condition_cleared");
            assert_eq!(
                metadata["resolution_detail"],
                "Running for 10 minutes without a restart."
            );
        }
        assert_eq!(fx.reload(cpu.id).await.status, "firing");
        assert_eq!(fx.reload(other_restart.id).await.status, "firing");
        assert_eq!(fx.reload(old.id).await.resolved_at, None);
        assert_eq!(fx.jobs.resolved(), 2);
        let sent = fx.notifications.sent();
        assert_eq!(sent.len(), 1, "one recovery message per container");
        assert!(sent[0].title.contains("2 alarms"), "{}", sent[0].title);

        // A second pass finds nothing left to do.
        let again = fx
            .service
            .resolve_cleared_container_alarms(container.id, &CONTAINER_LIFECYCLE_ALARM_TYPES, "x")
            .await
            .unwrap();
        assert!(again.is_empty());
        assert_eq!(fx.notifications.sent().len(), 1);
    }

    #[tokio::test]
    async fn existing_metadata_is_kept_when_the_reason_is_recorded() {
        let Some(fx) = alarm_db("existing_metadata_is_kept").await else {
            return;
        };
        let container = fx.container("web").await;
        let alarm = fx
            .alarm(Some(container.id), "high_memory", "firing", Utc::now())
            .await;
        alarms::ActiveModel {
            id: Set(alarm.id),
            metadata: Set(Some(serde_json::json!({ "memory_percent": 97.5 }))),
            ..Default::default()
        }
        .update(fx.db.as_ref())
        .await
        .unwrap();

        fx.service
            .resolve_cleared_container_alarms(
                container.id,
                &[AlarmType::HighMemory],
                "Memory back under threshold.",
            )
            .await
            .unwrap();

        let metadata = fx.reload(alarm.id).await.metadata.unwrap();
        assert_eq!(metadata["memory_percent"], 97.5);
        assert_eq!(metadata["resolution"], "condition_cleared");
        // A single alarm reuses its own "Resolved:" message.
        let sent = fx.notifications.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "Resolved: high_memory alarm");
    }

    #[tokio::test]
    async fn alarms_of_removed_containers_resolve_without_notifications() {
        let Some(fx) = alarm_db("alarms_of_removed_containers_resolve").await else {
            return;
        };
        let live = fx.container("live").await;
        let replaced = fx.container("replaced").await;
        deployment_containers::ActiveModel {
            id: Set(replaced.id),
            deleted_at: Set(Some(Utc::now())),
            ..Default::default()
        }
        .update(fx.db.as_ref())
        .await
        .unwrap();
        let fired = Utc::now() - Duration::days(20);
        let live_alarm = fx
            .alarm(Some(live.id), "container_restart", "firing", fired)
            .await;
        let replaced_alarm = fx
            .alarm(Some(replaced.id), "container_oom_killed", "firing", fired)
            .await;
        let orphan_alarm = fx.alarm(None, "high_cpu", "acknowledged", fired).await;
        // Not a container alarm type: an outage with no container is normal.
        let outage = fx.alarm(None, "outage", "firing", fired).await;

        let resolved = fx
            .service
            .resolve_alarms_of_removed_containers()
            .await
            .unwrap();

        assert_eq!(resolved, vec![replaced_alarm.id, orphan_alarm.id]);
        assert_eq!(fx.reload(live_alarm.id).await.status, "firing");
        assert_eq!(fx.reload(outage.id).await.status, "firing");
        let metadata = fx.reload(replaced_alarm.id).await.metadata.unwrap();
        assert_eq!(metadata["resolution"], "container_removed");
        assert_eq!(fx.jobs.resolved(), 2);
        assert!(fx.notifications.sent().is_empty());
    }
}
