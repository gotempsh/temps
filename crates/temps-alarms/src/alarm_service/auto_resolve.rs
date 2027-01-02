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

use std::collections::{BTreeMap, HashMap};

use chrono::Utc;
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, FromQueryResult, Statement, Value};
use temps_core::notifications::{
    NotificationData, NotificationPriority, NotificationSource, NotificationType,
};
use temps_entities::alarms;
use tracing::info;

use super::outbox::{with_notification, Kind, Owes, Stored};
use super::{resolved_job, AlarmError, AlarmService, AlarmType, ScopeNames};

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
/// `metadata.resolution` for an outage alarm of a monitor that checks its
/// application as up again.
const MONITOR_RECOVERED: &str = "monitor_recovered";
/// `metadata.resolution` for an outage alarm that was raised while Temps could
/// not tell how the application was.
const COULD_NOT_VERIFY: &str = "could_not_verify";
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
/// set to `$1` and `metadata.resolution_detail` to the SQL expression
/// `detail`. A stored `metadata` that is not a JSON object (absent, or a bare
/// `null`) starts from `{}`.
fn resolve_with_reason(detail: &str) -> String {
    format!(
        "status = 'resolved', \
         resolved_at = clock_timestamp(), \
         updated_at = clock_timestamp(), \
         metadata = (CASE WHEN jsonb_typeof(metadata) = 'object' THEN metadata ELSE '{{}}'::jsonb END) \
             || jsonb_build_object('resolution', $1::text, 'resolution_detail', {detail})"
    )
}

/// Why a monitor's outage alarms stop being open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorAlarmResolution {
    /// A check found the application up.
    Recovered,
    /// The alarm was raised while Temps could not tell how the application
    /// was; nothing showed it down, and nothing shows it up either.
    CouldNotVerify,
}

impl MonitorAlarmResolution {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Recovered => MONITOR_RECOVERED,
            Self::CouldNotVerify => COULD_NOT_VERIFY,
        }
    }
}

/// One condition the health monitor found cleared for a container: the
/// alarm types it clears and the human-readable reason recorded on each.
#[derive(Debug, Clone, Copy)]
pub struct ClearedCondition<'a> {
    pub alarm_types: &'a [AlarmType],
    pub detail: &'a str,
}

/// A resolved alarm and the notification stored with it.
type Recovered = (alarms::Model, Stored);

/// The `alarm_type IN (...)` list and the `CASE alarm_type WHEN ... END`
/// detail expression for `cleared`, with placeholders from `$first`, and
/// their values (type, detail, type, detail, ...).
fn cleared_condition_sql(
    cleared: &[ClearedCondition<'_>],
    first: usize,
) -> (String, String, Vec<Value>) {
    let mut types = Vec::new();
    let mut cases = Vec::new();
    let mut values = Vec::new();
    for condition in cleared {
        for alarm_type in condition.alarm_types {
            let type_param = first + values.len();
            types.push(format!("${type_param}"));
            cases.push(format!("WHEN ${type_param} THEN ${}::text", type_param + 1));
            values.push(Value::from(alarm_type.as_str()));
            values.push(Value::from(condition.detail));
        }
    }
    (
        types.join(", "),
        format!("CASE alarm_type {} END", cases.join(" ")),
        values,
    )
}

impl AlarmService {
    /// Resolve the open (firing or acknowledged) alarms of one container
    /// whose conditions have cleared, every condition found cleared on the
    /// same poll in one call.
    ///
    /// One guarded `UPDATE … RETURNING`, so a concurrent manual resolve
    /// cannot double-transition a row. Emits an `AlarmResolved` job per alarm
    /// and sends one recovery notification for the container (the alarm's
    /// own "Resolved:" message, with its detail, when only one cleared),
    /// never one per alarm or per condition: a container that crash-looped
    /// for an hour, or whose CPU and memory recover together, must not answer
    /// with several messages. Each condition's `detail` is stored as the
    /// `metadata.resolution_detail` of the alarms it cleared and shown in the
    /// notification.
    pub async fn resolve_cleared_container_alarms(
        &self,
        container_id: i32,
        cleared: &[ClearedCondition<'_>],
    ) -> Result<Vec<i32>, AlarmError> {
        let (type_list, detail_case, condition_values) = cleared_condition_sql(cleared, 3);
        if condition_values.is_empty() {
            return Ok(Vec::new());
        }
        let set = resolve_with_reason(&detail_case);
        let sql = format!(
            "UPDATE alarms SET {set} \
             WHERE container_id = $2 \
               AND status IN ('firing', 'acknowledged') \
               AND alarm_type IN ({type_list}) \
             RETURNING *"
        );
        let mut values: Vec<Value> = vec![CONDITION_CLEARED.into(), container_id.into()];
        values.extend(condition_values);

        let database_error = |e: DbErr| AlarmError::Database {
            operation: format!(
                "resolve cleared alarms {:?} of container {container_id}",
                cleared
                    .iter()
                    .flat_map(|condition| condition.alarm_types)
                    .map(AlarmType::as_str)
                    .collect::<Vec<_>>()
            ),
            reason: e.to_string(),
        };
        let owes = Owes::recovery(Some(&[])).together();
        let mut recovered = self
            .db
            .query_all(with_notification(
                &sql,
                values,
                &owes,
                Some(self.linked_account()),
            ))
            .await
            .map_err(database_error)?
            .iter()
            .map(|row| {
                Ok((
                    alarms::Model::from_query_result(row, "")?,
                    Stored::from_row(row),
                ))
            })
            .collect::<Result<Vec<_>, DbErr>>()
            .map_err(database_error)?;
        if recovered.is_empty() {
            return Ok(Vec::new());
        }
        recovered.sort_by_key(|(alarm, _)| alarm.id);
        let resolved: Vec<alarms::Model> =
            recovered.iter().map(|(alarm, _)| alarm.clone()).collect();

        info!(
            container_id,
            resolved = resolved.len(),
            "Resolved container alarms whose condition cleared"
        );
        self.emit_resolved_jobs(&resolved).await;
        self.send_container_recovery_notification(&recovered).await;
        Ok(resolved.into_iter().map(|alarm| alarm.id).collect())
    }

    /// Resolve the open (firing or acknowledged) outage alarms of one uptime
    /// monitor, whichever deployment was current when each was raised, or only
    /// those of them in `only`.
    ///
    /// Emits an `AlarmResolved` job per alarm but no notification: the caller
    /// sends the monitor's own, once.
    pub async fn resolve_monitor_outage_alarms(
        &self,
        project_id: i32,
        monitor_id: i32,
        only: Option<&[i32]>,
        reason: MonitorAlarmResolution,
        detail: &str,
    ) -> Result<Vec<i32>, AlarmError> {
        let set = resolve_with_reason("$2::text");
        let only_ids = match only {
            Some(ids) => format!(
                "AND id IN ({}) ",
                ids.iter()
                    .map(i32::to_string)
                    .chain(["0".to_string()])
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            None => String::new(),
        };
        let sql = format!(
            "UPDATE alarms SET {set} \
             WHERE project_id = $3 \
               AND status IN ('firing', 'acknowledged') \
               AND alarm_type = $4 \
               AND metadata->>'monitor_id' = $5 \
               {only_ids}\
             RETURNING *"
        );
        let mut resolved = alarms::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            [
                reason.as_str().into(),
                detail.into(),
                project_id.into(),
                AlarmType::Outage.as_str().into(),
                monitor_id.to_string().into(),
            ],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|e| AlarmError::Database {
            operation: format!("resolve outage alarms of monitor {monitor_id}"),
            reason: e.to_string(),
        })?;
        resolved.sort_by_key(|alarm| alarm.id);
        if !resolved.is_empty() {
            info!(
                monitor_id,
                resolved = resolved.len(),
                resolution = reason.as_str(),
                "Resolved outage alarms of a monitor"
            );
            self.emit_resolved_jobs(&resolved).await;
        }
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
        let set = resolve_with_reason("$2::text");
        let sql = format!(
            "UPDATE alarms SET {set} \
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
            self.emit(alarm.id, resolved_job(alarm)).await;
        }
    }

    /// One recovery notification for a container whose alarms cleared, or one
    /// per severity they had and per set of destinations that were told of
    /// them, as they were stored. Each
    /// carries the notification source of every alarm it reports, so a
    /// destination that forwards any of them receives it, and one that
    /// forwards several receives it once.
    async fn send_container_recovery_notification(&self, recovered: &[Recovered]) {
        let mut groups: BTreeMap<(&str, Option<i64>), Vec<&Recovered>> = BTreeMap::new();
        for alarm in recovered {
            // One whose page reached nobody is not announced.
            if !matches!(alarm.1, Stored::Nothing) {
                groups
                    .entry((&alarm.0.severity, alarm.1.id()))
                    .or_default()
                    .push(alarm);
            }
        }
        let mixed = groups.len() > 1;
        for recovered in groups.values() {
            let [(first, stored), others @ ..] = recovered.as_slice() else {
                continue;
            };
            let notification = if others.is_empty() {
                self.recovery_notification(first, &mut ScopeNames::default())
                    .await
            } else {
                let alarms: Vec<&alarms::Model> =
                    recovered.iter().map(|(alarm, _)| alarm).collect();
                self.recovery_of_several(first, &alarms, mixed).await
            };
            self.send_stored(stored, Kind::Resolved, &first.severity, notification, &[])
                .await;
        }
    }

    /// The recovery of container alarms sharing a severity, carrying the
    /// recorded `resolution_detail` of each. When others `mixed` with them
    /// recover on their own, the title says the severity and the types, so the
    /// messages can be told apart and do not throttle each other.
    pub(super) async fn recovery_of_several(
        &self,
        first: &alarms::Model,
        resolved: &[&alarms::Model],
        mixed: bool,
    ) -> NotificationData {
        let mut details: Vec<&str> = Vec::new();
        for detail in resolved.iter().copied().filter_map(resolution_detail) {
            if !details.contains(&detail) {
                details.push(detail);
            }
        }
        let container_name = first
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("container_name"))
            .and_then(|name| name.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| match first.container_id {
                Some(container_id) => format!("container {container_id}"),
                None => "a removed container".to_string(),
            });
        let mut by_type: HashMap<&str, usize> = HashMap::new();
        for alarm in resolved {
            *by_type.entry(alarm.alarm_type.as_str()).or_default() += 1;
        }
        let mut counts: Vec<String> = by_type
            .into_iter()
            .map(|(alarm_type, count)| format!("{count} {alarm_type}"))
            .collect();
        counts.sort();
        let (severity, types) = if mixed {
            let mut types: Vec<&str> = resolved
                .iter()
                .map(|alarm| alarm.alarm_type.as_str())
                .collect();
            types.sort_unstable();
            types.dedup();
            (
                format!(" {}", first.severity),
                format!(" ({})", types.join(", ")),
            )
        } else {
            (String::new(), String::new())
        };

        let mut metadata = self
            .build_notification_metadata(first.project_id, first.service_id, first.environment_id)
            .await;
        metadata.insert("status".to_string(), "resolved".to_string());
        metadata.insert("container".to_string(), container_name.clone());
        let sources = recovery_sources(resolved);

        NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: format!(
                "Resolved: {}{severity} alarms{types} for container '{container_name}'",
                resolved.len(),
            ),
            message: format!("{}\nResolved: {}.", details.join("\n"), counts.join(", ")),
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: super::recovery_severity(first),
            timestamp: first.resolved_at.unwrap_or_else(Utc::now),
            metadata,
            bypass_throttling: false,
            project_id: first.project_id,
            environment_id: first.environment_id,
            source: sources.first().copied(),
            extra_sources: sources.iter().skip(1).copied().collect(),
        }
    }
}

/// The notification sources of the resolved alarms, sorted and without
/// repeats, whatever order the alarms come in.
fn recovery_sources(resolved: &[&alarms::Model]) -> Vec<NotificationSource> {
    let mut sources: Vec<NotificationSource> = resolved
        .iter()
        .filter_map(|alarm| AlarmType::parse_alarm_type(&alarm.alarm_type))
        .map(|alarm_type| alarm_type.notification_source())
        .collect();
    sources.sort_unstable();
    sources.dedup();
    sources
}

/// The `metadata.resolution_detail` an automatic resolve recorded.
pub(super) fn resolution_detail(alarm: &alarms::Model) -> Option<&str> {
    alarm.metadata.as_ref()?.get("resolution_detail")?.as_str()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{alarm_db, RecordingJobs, RecordingNotifications};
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

    #[test]
    fn each_cleared_type_binds_its_own_detail() {
        let (types, case, values) = cleared_condition_sql(
            &[
                ClearedCondition {
                    alarm_types: &[AlarmType::HighCpu],
                    detail: "cpu",
                },
                ClearedCondition {
                    alarm_types: &[AlarmType::HighMemory],
                    detail: "memory",
                },
            ],
            3,
        );
        assert_eq!(types, "$3, $5");
        assert_eq!(
            case,
            "CASE alarm_type WHEN $3 THEN $4::text WHEN $5 THEN $6::text END"
        );
        assert_eq!(values.len(), 4);

        let (_, _, none) = cleared_condition_sql(&[], 3);
        assert!(none.is_empty());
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
                &[ClearedCondition {
                    alarm_types: &CONTAINER_LIFECYCLE_ALARM_TYPES,
                    detail: "Running for 10 minutes without a restart.",
                }],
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
        assert!(
            sent[0]
                .message
                .contains("Running for 10 minutes without a restart."),
            "{}",
            sent[0].message
        );

        // A second pass finds nothing left to do.
        let again = fx
            .service
            .resolve_cleared_container_alarms(
                container.id,
                &[ClearedCondition {
                    alarm_types: &CONTAINER_LIFECYCLE_ALARM_TYPES,
                    detail: "x",
                }],
            )
            .await
            .unwrap();
        assert!(again.is_empty());
        assert_eq!(fx.notifications.sent().len(), 1);
    }

    /// Alarms of one container that recover together are announced on the
    /// routes of each severity they had, under titles that do not throttle
    /// one another.
    #[tokio::test]
    async fn a_container_recovers_once_per_severity_its_alarms_had() {
        let alarm = |id: i32, severity: &str| alarms::Model {
            id,
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: Some(7),
            service_id: None,
            alarm_type: "high_cpu".into(),
            severity: severity.into(),
            status: "resolved".into(),
            title: format!("Synthetic alarm {id}"),
            message: None,
            metadata: Some(serde_json::json!({"container_name": "web"})),
            fired_at: Utc::now(),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        for (severities, expected) in [
            (
                vec!["critical", "critical"],
                vec![("Resolved: 2 alarms for container 'web'", "critical")],
            ),
            (
                vec!["warning", "critical", "warning", "critical", "info"],
                vec![
                    (
                        "Resolved: 2 critical alarms (high_cpu) for container 'web'",
                        "critical",
                    ),
                    ("Resolved: Synthetic alarm 4", "info"),
                    (
                        "Resolved: 2 warning alarms (high_cpu) for container 'web'",
                        "warning",
                    ),
                ],
            ),
        ] {
            let notifications = std::sync::Arc::new(RecordingNotifications::default());
            let service = AlarmService::new(
                std::sync::Arc::new(
                    sea_orm::MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
                ),
                notifications.clone(),
                std::sync::Arc::new(RecordingJobs::default()),
            );
            let recovered: Vec<_> = (0..)
                .zip(severities)
                .map(|(id, severity)| (alarm(id, severity), Stored::Unknown))
                .collect();
            service
                .send_container_recovery_notification(&recovered)
                .await;
            let sent = notifications.sent();
            let sent: Vec<_> = sent
                .iter()
                .map(|sent| (sent.title.as_str(), sent.severity.as_deref().unwrap_or("-")))
                .collect();
            assert_eq!(sent, expected);
        }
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
                &[ClearedCondition {
                    alarm_types: &[AlarmType::HighMemory],
                    detail: "Memory back under threshold.",
                }],
            )
            .await
            .unwrap();

        let metadata = fx.reload(alarm.id).await.metadata.unwrap();
        assert_eq!(metadata["memory_percent"], 97.5);
        assert_eq!(metadata["resolution"], "condition_cleared");
        // A single alarm reuses its own "Resolved:" message, with the reason.
        let sent = fx.notifications.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "Resolved: high_memory alarm");
        assert!(
            sent[0].message.contains("Memory back under threshold."),
            "{}",
            sent[0].message
        );
    }

    #[tokio::test]
    async fn a_combined_recovery_is_one_notification_carrying_every_source() {
        let Some(fx) = alarm_db("combined_recovery_sources").await else {
            return;
        };
        let fired = Utc::now() - Duration::hours(1);
        // Either alarm may be the older one: the recovery must not depend on which.
        for (name, first, second) in [
            ("lifecycle-first", "container_restart", "high_cpu"),
            ("metric-first", "high_cpu", "container_restart"),
        ] {
            let container = fx.container(name).await;
            let older = fx.alarm(Some(container.id), first, "firing", fired).await;
            let newer = fx.alarm(Some(container.id), second, "firing", fired).await;
            let before = fx.notifications.sent().len();

            let resolved = fx
                .service
                .resolve_cleared_container_alarms(
                    container.id,
                    &[
                        ClearedCondition {
                            alarm_types: &CONTAINER_LIFECYCLE_ALARM_TYPES,
                            detail: "Stable for 10 minutes.",
                        },
                        ClearedCondition {
                            alarm_types: &[AlarmType::HighCpu],
                            detail: "CPU back at 10%.",
                        },
                    ],
                )
                .await
                .unwrap();

            assert_eq!(resolved, vec![older.id, newer.id], "{name}");
            let sent = fx.notifications.sent();
            assert_eq!(
                sent.len() - before,
                1,
                "{name}: one recovery, so a destination accepting both sources gets it once: {sent:?}"
            );
            let recovery = sent.last().expect("a recovery notification");
            assert!(
                recovery.title.contains("2 alarms"),
                "{name}: {}",
                recovery.title
            );
            assert!(
                recovery.message.contains("Stable for 10 minutes."),
                "{name}"
            );
            assert!(recovery.message.contains("CPU back at 10%."), "{name}");
            assert_eq!(
                recovery.source,
                Some(NotificationSource::MetricAlert),
                "{name}"
            );
            assert_eq!(
                recovery.extra_sources,
                vec![NotificationSource::Deployment],
                "{name}: a destination filtered on either source still receives it"
            );
            assert_eq!(recovery.project_id, Some(fx.project_id), "{name}");
        }
    }

    #[tokio::test]
    async fn conditions_cleared_together_record_their_own_detail_and_notify_once() {
        let Some(fx) = alarm_db("conditions_cleared_together").await else {
            return;
        };
        let container = fx.container("web").await;
        let fired = Utc::now() - Duration::hours(1);
        let cpu = fx
            .alarm(Some(container.id), "high_cpu", "firing", fired)
            .await;
        let memory = fx
            .alarm(Some(container.id), "high_memory", "acknowledged", fired)
            .await;

        let resolved = fx
            .service
            .resolve_cleared_container_alarms(
                container.id,
                &[
                    ClearedCondition {
                        alarm_types: &CONTAINER_LIFECYCLE_ALARM_TYPES,
                        detail: "Stable for 10 minutes.",
                    },
                    ClearedCondition {
                        alarm_types: &[AlarmType::HighCpu],
                        detail: "CPU back at 10%.",
                    },
                    ClearedCondition {
                        alarm_types: &[AlarmType::HighMemory],
                        detail: "Memory back at 20%.",
                    },
                ],
            )
            .await
            .unwrap();

        assert_eq!(resolved, vec![cpu.id, memory.id]);
        let cpu_metadata = fx.reload(cpu.id).await.metadata.unwrap();
        assert_eq!(cpu_metadata["resolution_detail"], "CPU back at 10%.");
        let memory_metadata = fx.reload(memory.id).await.metadata.unwrap();
        assert_eq!(memory_metadata["resolution_detail"], "Memory back at 20%.");
        let sent = fx.notifications.sent();
        assert_eq!(sent.len(), 1, "one recovery message per container");
        assert!(
            sent[0].message.contains("CPU back at 10%."),
            "{}",
            sent[0].message
        );
        assert!(
            sent[0].message.contains("Memory back at 20%."),
            "{}",
            sent[0].message
        );
        // No lifecycle alarm was open, so its reason is not claimed.
        assert!(!sent[0].message.contains("Stable"), "{}", sent[0].message);
    }

    #[tokio::test]
    async fn a_monitors_outage_alarms_resolve_together_and_quietly() {
        let Some(fx) = alarm_db("a_monitors_outage_alarms_resolve").await else {
            return;
        };
        let fired = Utc::now() - Duration::days(2);
        let of_monitor = |alarm: alarms::Model, monitor_id: i32| {
            let db = fx.db.clone();
            async move {
                alarms::ActiveModel {
                    id: Set(alarm.id),
                    metadata: Set(Some(serde_json::json!({ "monitor_id": monitor_id }))),
                    ..Default::default()
                }
                .update(db.as_ref())
                .await
                .unwrap()
            }
        };
        let firing = of_monitor(fx.alarm(None, "outage", "firing", fired).await, 7).await;
        // Raised for a deployment that is no longer the current one.
        let old = of_monitor(fx.alarm(None, "outage", "acknowledged", fired).await, 7).await;
        alarms::ActiveModel {
            id: Set(old.id),
            deployment_id: Set(None),
            ..Default::default()
        }
        .update(fx.db.as_ref())
        .await
        .unwrap();
        let other_monitor = of_monitor(fx.alarm(None, "outage", "firing", fired).await, 77).await;
        let other_type = of_monitor(fx.alarm(None, "high_cpu", "firing", fired).await, 7).await;
        let unnamed = fx.alarm(None, "outage", "firing", fired).await;

        let resolve = || {
            fx.service.resolve_monitor_outage_alarms(
                fx.project_id,
                7,
                None,
                MonitorAlarmResolution::CouldNotVerify,
                "Not shown to be down.",
            )
        };
        let none_chosen = fx
            .service
            .resolve_monitor_outage_alarms(
                fx.project_id,
                7,
                Some(&[other_monitor.id]),
                MonitorAlarmResolution::Recovered,
                "Up again.",
            )
            .await
            .unwrap();
        assert!(none_chosen.is_empty());
        assert_eq!(resolve().await.unwrap(), vec![firing.id, old.id]);
        let metadata = fx.reload(firing.id).await.metadata.unwrap();
        assert_eq!(metadata["monitor_id"], 7);
        assert_eq!(metadata["resolution"], "could_not_verify");
        assert_eq!(metadata["resolution_detail"], "Not shown to be down.");
        for id in [other_monitor.id, other_type.id, unnamed.id] {
            assert_eq!(fx.reload(id).await.status, "firing");
        }
        assert_eq!(fx.jobs.resolved(), 2);
        assert!(fx.notifications.sent().is_empty());
        assert!(resolve().await.unwrap().is_empty());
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
