// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What is open for a monitor in the database, whoever opened it and when.
//!
//! The state machine lives in memory, so a process that starts (an upgrade,
//! a restart) finds incidents and alarms of an outage it never saw begin.
//! Without this, the first check that finds the application up would resolve
//! nothing, and the first one that finds it down would open a second incident.

use super::*;
use crate::alarm_service::MonitorAlarmResolution;
use sea_orm::FromQueryResult;

/// The `WHERE` of an incident this service opened and nobody has touched:
/// no update was posted, no public title was written, and it still carries
/// the title and status it was opened with. Anything else is an operator's.
///
/// `$1` is the project, `$2` the monitor.
pub(super) const UNTOUCHED_AUTOMATIC_INCIDENT: &str = r#"
    i.project_id = $1
    AND i.monitor_id = $2
    AND i.status = 'investigating'
    AND i.public_title IS NULL
    AND (i.title LIKE '% is degraded' OR i.title LIKE '% is down')
    AND NOT EXISTS (SELECT 1 FROM status_incident_updates u WHERE u.incident_id = i.id)
"#;

impl OutageDetectionService {
    /// The state of a monitor this process has not seen yet, from the incident
    /// left open for it. `None` when nothing is open.
    ///
    /// `checked` is the check being processed. An open alarm without an
    /// incident (pausing a deployment resolves only the incident) is enough
    /// for a check that finds the application up to be a recovery, but not for
    /// one that finds it down to raise no incident: that one opens the outage
    /// as soon as the saved checks show enough failures in a row (a paused
    /// deployment records none, so the failures before the pause count), and
    /// the recovery that follows resolves the alarm instead of leaving it
    /// behind a state that counts the failure as operational. When the saved
    /// checks show too few failures to open it, the state remembers the
    /// alarm, and the next success is its recovery.
    pub(super) async fn restore_state(
        &self,
        monitor: &status_monitors::Model,
        checked: MonitorStatus,
    ) -> Result<Option<MonitorState>, OutageError> {
        #[derive(FromQueryResult)]
        struct OpenIncident {
            id: i32,
            severity: String,
        }
        #[derive(FromQueryResult)]
        struct OpenAlarm {
            severity: String,
        }
        let incident = OpenIncident::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT i.id, i.severity FROM status_incidents i \
                 WHERE {UNTOUCHED_AUTOMATIC_INCIDENT} \
                 ORDER BY i.started_at DESC, i.id DESC LIMIT 1"
            ),
            [monitor.project_id.into(), monitor.id.into()],
        ))
        .one(self.db.as_ref())
        .await?;
        if let Some(incident) = incident {
            return Ok(Some(MonitorState {
                status: if incident.severity == IncidentSeverity::Minor.as_str() {
                    MonitorStatus::Degraded
                } else {
                    MonitorStatus::Down
                },
                active_incident_id: Some(incident.id),
                consecutive_failures: self.failure_threshold_of(monitor),
                unresolved_alarm: None,
            }));
        }
        let threshold = self.failure_threshold_of(monitor);
        if checked.is_outage() && threshold <= 1 {
            return Ok(None);
        }
        let alarm = OpenAlarm::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT severity FROM alarms \
             WHERE project_id = $1 AND status IN ('firing', 'acknowledged') \
               AND alarm_type = 'outage' AND metadata->>'monitor_id' = $2 \
             ORDER BY fired_at DESC LIMIT 1",
            [monitor.project_id.into(), monitor.id.to_string().into()],
        ))
        .one(self.db.as_ref())
        .await?;
        Ok(alarm.map(|alarm| {
            let alarmed = if alarm.severity == AlarmSeverity::Critical.as_str() {
                MonitorStatus::Down
            } else {
                MonitorStatus::Degraded
            };
            if checked.is_outage() {
                // One failure short of the threshold: this check opens it,
                // unless the saved checks show fewer failures in a row (the
                // threshold was raised since). Then the alarm stays
                // remembered, so the next success still resolves it.
                return MonitorState {
                    consecutive_failures: threshold - 1,
                    unresolved_alarm: Some(alarmed),
                    ..MonitorState::OPERATIONAL
                };
            }
            MonitorState {
                status: alarmed,
                active_incident_id: None,
                consecutive_failures: threshold,
                unresolved_alarm: None,
            }
        }))
    }

    /// Resolve every untouched automatic incident of a monitor that recovered:
    /// the one in the state, and any an earlier process left open.
    pub(super) async fn resolve_open_incidents(
        &self,
        project_id: i32,
        monitor_id: i32,
    ) -> Result<(), OutageError> {
        let resolved = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE status_incidents i \
                     SET status = 'resolved', resolved_at = NOW(), updated_at = NOW() \
                     WHERE {UNTOUCHED_AUTOMATIC_INCIDENT}"
                ),
                [project_id.into(), monitor_id.into()],
            ))
            .await?
            .rows_affected();
        if resolved > 0 {
            info!(
                monitor_id,
                resolved, "Resolved the incidents left open for a recovered monitor"
            );
        }
        Ok(())
    }

    /// Resolve a recovered monitor's outage alarms, of any deployment. Quiet:
    /// the recovery notification is the one message of it.
    pub(super) async fn resolve_outage_alarm(&self, event: &OutageEvent) {
        if let Err(e) = self
            .alarm_service
            .resolve_monitor_outage_alarms(
                event.project_id,
                event.monitor_id,
                None,
                MonitorAlarmResolution::Recovered,
                "The monitor's checks find the application up again.",
            )
            .await
        {
            error!(
                "Failed to resolve outage alarms for monitor {}: {}",
                event.monitor_id, e
            );
        }
    }
}
