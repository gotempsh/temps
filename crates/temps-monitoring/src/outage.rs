// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Outage detection and notification service
//!
//! Monitors status checks for state transitions and sends alerts when outages occur.

use crate::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, Iterable, Order, QueryFilter, QueryOrder, QuerySelect, Set, Statement,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use temps_core::notifications::{
    NotificationData, NotificationPriority, NotificationService, NotificationSource,
    NotificationType,
};
use temps_core::{AutopilotTriggerJob, Job, JobQueue, JobReceiver, SavedStatusCheck};
use temps_entities::{
    deployments, environments, projects, status_checks, status_incidents, status_monitors,
};
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

mod open_outage;
#[cfg(test)]
mod threshold_tests;
mod unverified;
#[cfg(test)]
mod upgrade_tests;

/// Monitor status states
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitorStatus {
    Operational,
    Degraded,
    Down,
}

impl MonitorStatus {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "operational" => Self::Operational,
            "degraded" | "partial_outage" => Self::Degraded,
            "down" | "major_outage" => Self::Down,
            _ => Self::Operational,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Operational => "operational",
            Self::Degraded => "degraded",
            Self::Down => "down",
        }
    }

    /// Check if this status represents an outage
    pub fn is_outage(&self) -> bool {
        matches!(self, Self::Degraded | Self::Down)
    }
}

/// Whether a recorded check says nothing about the application, so it is
/// neither an outage nor a recovery.
fn says_nothing(status: &str) -> bool {
    use temps_core::environment_address::{NO_ADDRESS_CHECK_STATUS, UNVERIFIED_CHECK_STATUS};
    status == NO_ADDRESS_CHECK_STATUS || status == UNVERIFIED_CHECK_STATUS
}

/// Incident severity levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IncidentSeverity {
    Minor,
    Major,
    Critical,
}

impl IncidentSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Minor => "minor",
            Self::Major => "major",
            Self::Critical => "critical",
        }
    }

    pub fn from_status(status: MonitorStatus) -> Self {
        match status {
            MonitorStatus::Degraded => Self::Minor,
            MonitorStatus::Down => Self::Major,
            MonitorStatus::Operational => Self::Minor,
        }
    }

    pub fn to_priority(&self) -> NotificationPriority {
        match self {
            Self::Minor => NotificationPriority::Normal,
            Self::Major => NotificationPriority::High,
            Self::Critical => NotificationPriority::Critical,
        }
    }
}

/// Cached monitor state
#[derive(Debug, Clone)]
struct MonitorState {
    status: MonitorStatus,
    active_incident_id: Option<i32>,
    consecutive_failures: u32,
    /// The status of an outage alarm an earlier process left firing without
    /// its incident (pausing a deployment resolves only the incident), while
    /// this state counts no outage. The next successful check is the recovery
    /// that resolves it, whatever the failures before it opened.
    unresolved_alarm: Option<MonitorStatus>,
}

impl MonitorState {
    /// A monitor with no outage and no failed check counted.
    const OPERATIONAL: Self = Self {
        status: MonitorStatus::Operational,
        active_incident_id: None,
        consecutive_failures: 0,
        unresolved_alarm: None,
    };
}

/// The failures in a row some of a monitor's saved checks show.
struct StoredRun {
    failed: u32,
    /// Whether earlier checks cannot change the count: it reached the limit,
    /// or a check that ends the run was found.
    decided: bool,
}

/// How far back a monitor's last `checks` checks normally reach: twice their
/// intervals, so late ones fit too, and at least a day.
fn recent_history(monitor: &status_monitors::Model, checks: u32) -> Duration {
    let intervals = i64::from(monitor.check_interval_seconds.max(0)) * i64::from(checks) * 2;
    Duration::seconds(intervals).max(Duration::days(1))
}

/// The state a check leaves, and the status it moved from when the change is one to report.
fn advance(
    previous: Option<&MonitorState>,
    checked: MonitorStatus,
    threshold: u32,
) -> (MonitorState, Option<MonitorStatus>) {
    let previous = previous.unwrap_or(&MonitorState::OPERATIONAL);
    let consecutive_failures = if checked.is_outage() {
        previous.consecutive_failures.saturating_add(1)
    } else {
        0
    };
    // A failed check opens an outage only once enough of them came in a row.
    let status = if checked.is_outage()
        && !previous.status.is_outage()
        && consecutive_failures < threshold
    {
        previous.status
    } else {
        checked
    };
    // An alarm left firing waits for a success (its recovery) or for an
    // outage that opens (whose recovery resolves it too).
    let unresolved_alarm = if checked.is_outage() && !status.is_outage() {
        previous.unresolved_alarm
    } else {
        None
    };
    let next = MonitorState {
        status,
        active_incident_id: if status.is_outage() {
            previous.active_incident_id
        } else {
            None
        },
        consecutive_failures,
        unresolved_alarm,
    };
    let reported_from = match previous.unresolved_alarm {
        Some(alarm) if !checked.is_outage() => alarm,
        _ => previous.status,
    };
    let transition_from = (reported_from != status).then_some(reported_from);
    (next, transition_from)
}

/// Outage event for notification
#[derive(Debug, Clone, Serialize)]
pub struct OutageEvent {
    pub monitor_id: i32,
    pub monitor_name: String,
    pub project_id: i32,
    /// Human-readable project slug (e.g. "my-app"), resolved once at event
    /// construction time so notification providers never have to show the
    /// raw `project_id` to a human. Falls back to `format!("project #{id}")`
    /// if the project can't be looked up (e.g. deleted between checks).
    pub project_slug: String,
    pub environment_id: Option<i32>,
    pub previous_status: MonitorStatus,
    pub current_status: MonitorStatus,
    pub error_message: Option<String>,
    pub incident_id: Option<i32>,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Debug, Error)]
pub enum OutageError {
    #[error("Database error: {0}")]
    Database(sea_orm::DbErr),
    #[error("Monitor not found: {0}")]
    MonitorNotFound(i32),
    #[error("Failed to resolve the outage alarms of monitor {monitor_id}: {reason}")]
    Alarms { monitor_id: i32, reason: String },
    #[error("Failed to send the {kind} notification for monitor {monitor_id}: {reason}")]
    Notification {
        monitor_id: i32,
        kind: &'static str,
        reason: String,
    },
}

impl From<sea_orm::DbErr> for OutageError {
    fn from(err: sea_orm::DbErr) -> Self {
        OutageError::Database(err)
    }
}

/// Outage detection and notification service
pub struct OutageDetectionService {
    db: Arc<DatabaseConnection>,
    notification_service: Arc<dyn NotificationService>,
    alarm_service: Arc<AlarmService>,
    /// Optional job queue for emitting workflow triggers on outage events.
    /// When set, monitoring.downtime workflows will be fired automatically.
    job_queue: Option<Arc<dyn JobQueue>>,
    /// Cache of monitor states to detect transitions
    monitor_states: RwLock<HashMap<i32, MonitorState>>,
    /// What was left open when each unverified monitor was last judged, so
    /// its history is not read again on every check.
    reviewed_unverified: RwLock<HashMap<i32, unverified::Reviewed>>,
    /// The last check `scan_monitors` judged for each monitor, so reading the
    /// same check again on the next scan does not count it twice.
    scanned_checks: RwLock<HashMap<i32, i32>>,
    /// Number of consecutive failures before triggering alert
    failure_threshold: u32,
    /// Minimum time between alerts for same monitor (to avoid spam)
    alert_cooldown: Duration,
}

impl OutageDetectionService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        notification_service: Arc<dyn NotificationService>,
        alarm_service: Arc<AlarmService>,
    ) -> Self {
        Self {
            db,
            notification_service,
            alarm_service,
            job_queue: None,
            monitor_states: RwLock::new(HashMap::new()),
            reviewed_unverified: RwLock::new(HashMap::new()),
            scanned_checks: RwLock::new(HashMap::new()),
            failure_threshold: 1, // Alert on first failure
            alert_cooldown: Duration::minutes(5),
        }
    }

    /// Attach a job queue so this service can emit workflow trigger events
    /// when outages are detected.
    pub fn with_job_queue(mut self, queue: Arc<dyn JobQueue>) -> Self {
        self.job_queue = Some(queue);
        self
    }

    /// Failed checks in a row that open an outage for a monitor that sets none.
    pub fn with_failure_threshold(mut self, threshold: u32) -> Self {
        self.failure_threshold = threshold.max(1);
        self
    }

    /// Failed checks in a row that open an outage for this monitor.
    fn failure_threshold_of(&self, monitor: &status_monitors::Model) -> u32 {
        monitor
            .failure_threshold
            .and_then(|threshold| u32::try_from(threshold).ok())
            .filter(|threshold| *threshold >= 1)
            .unwrap_or(self.failure_threshold)
    }

    /// Configure the alert cooldown
    pub fn with_alert_cooldown(mut self, cooldown: Duration) -> Self {
        self.alert_cooldown = cooldown;
        self
    }

    /// Check if the environment's current deployment is paused. Always a
    /// live read: this gates whether a status check gets to create an
    /// incident/notification at all, so it must reflect `pause_deployment`'s
    /// state at the moment this specific check is processed.
    async fn is_deployment_paused(&self, environment_id: Option<i32>) -> bool {
        Self::is_deployment_paused_conn(self.db.as_ref(), environment_id).await
    }

    /// Same check as [`Self::is_deployment_paused`], but against a caller-supplied
    /// connection/transaction rather than always `self.db`. Used by
    /// [`Self::handle_outage_event`] to re-check pause state and create the
    /// incident inside the SAME transaction, holding a Postgres advisory lock
    /// keyed on the environment for the whole thing — see that function's
    /// comment for why a plain re-check (a separate read followed later by a
    /// separate write) isn't actually enough to close the race.
    async fn is_deployment_paused_conn<C: ConnectionTrait>(
        conn: &C,
        environment_id: Option<i32>,
    ) -> bool {
        let Some(environment_id) = environment_id else {
            return false;
        };
        let Some(current_deployment_id) = environments::Entity::find_by_id(environment_id)
            .one(conn)
            .await
            .ok()
            .flatten()
            .and_then(|e| e.current_deployment_id)
        else {
            return false;
        };
        deployments::Entity::find_by_id(current_deployment_id)
            .select_only()
            .columns(deployments::Column::iter().filter(|column| !matches!(column, deployments::Column::State)))
            // Reuse the pause gate for an inapplicable HTTP monitor. This also
            // suppresses old queued HTTP failures after a worker is promoted,
            // including the final check under the incident's advisory lock.
            .column_as(sea_orm::sea_query::Expr::cust(r#"CASE WHEN static_dir_location IS NULL
                AND EXISTS (SELECT 1 FROM deployment_containers c WHERE c.deployment_id = deployments.id AND c.deleted_at IS NULL)
                AND NOT EXISTS (SELECT 1 FROM deployment_containers c WHERE c.deployment_id = deployments.id AND c.deleted_at IS NULL AND c.container_port IS NOT NULL)
                THEN 'paused' ELSE state END"#), deployments::Column::State)
            .one(conn)
            .await
            .ok()
            .flatten()
            .map(|d| d.state == "paused")
            .unwrap_or(false)
    }

    /// Whether `monitor_id` is covered right now by a maintenance window of
    /// a status page that still shows it (ADR 108 D2). A failed read counts
    /// as "not in maintenance": an alert too many beats a silenced outage.
    async fn is_in_maintenance(&self, monitor_id: i32, now: chrono::DateTime<Utc>) -> bool {
        #[derive(Debug, sea_orm::FromQueryResult)]
        struct InMaintenance {
            covered: bool,
        }
        let statement = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
            SELECT EXISTS (
                SELECT 1
                FROM status_page_maintenance_monitors mm
                JOIN status_page_maintenances m ON m.id = mm.maintenance_id
                JOIN status_page_monitors spm
                  ON spm.status_page_id = m.status_page_id AND spm.monitor_id = mm.monitor_id
                WHERE mm.monitor_id = $1
                  AND m.cancelled_at IS NULL
                  AND m.starts_at <= $2
                  AND m.ends_at > $2
            ) AS covered
            "#,
            [monitor_id.into(), now.into()],
        );
        match <InMaintenance as sea_orm::FromQueryResult>::find_by_statement(statement)
            .one(self.db.as_ref())
            .await
        {
            Ok(row) => row.is_some_and(|row| row.covered),
            Err(e) => {
                warn!(
                    monitor_id,
                    error = %e,
                    "failed to read maintenance windows; processing the check as usual"
                );
                false
            }
        }
    }

    /// How many of a monitor's saved checks failed in a row, up to and
    /// including the check being judged (`up_to`, else the latest saved),
    /// counting at most `limit`. This is the authoritative count: it
    /// confirms an outage as well as cancelling one, so a completion that
    /// never reached this process (a failed send, a lagging or restarted
    /// listener) loses no failure and hides no success.
    ///
    /// - Checks saved after the judged one are not read: when the detector
    ///   lags behind the scheduler, a later success must not cancel the
    ///   failures before it.
    /// - A check of another target ([`status_monitors::Model::checked_subject`])
    ///   ends the run: failures of a replaced target prove nothing about the
    ///   current one. A check saved without a subject counts for the current
    ///   target.
    /// - Checks that say nothing about the application, and checks saved
    ///   while a maintenance window covered the monitor (which the detector
    ///   ignored), are skipped: they neither count nor break the run.
    ///
    /// `status_checks` keeps 90 days in daily partitions, the older ones
    /// compressed, so the recent ones are read first. They decide the count
    /// unless they hold only a run shorter than `limit`: it may then have
    /// begun before them (a monitor that was paused, or checked for the
    /// first time), and the whole history is read.
    async fn stored_failures_in_a_row(
        &self,
        monitor: &status_monitors::Model,
        up_to: Option<SavedStatusCheck>,
        limit: u32,
    ) -> Result<u32, OutageError> {
        let judged_at = up_to.map_or_else(Utc::now, |check| check.checked_at);
        let recent = judged_at.checked_sub_signed(recent_history(monitor, limit));
        if let Some(recent) = recent {
            let run = self.stored_run(monitor, up_to, Some(recent), limit).await?;
            if run.decided {
                return Ok(run.failed);
            }
        }
        Ok(self.stored_run(monitor, up_to, None, limit).await?.failed)
    }

    /// The failures in a row that end at `up_to` (else at the latest saved
    /// check), among the checks saved at or after `since`.
    async fn stored_run(
        &self,
        monitor: &status_monitors::Model,
        up_to: Option<SavedStatusCheck>,
        since: Option<DateTime<Utc>>,
        limit: u32,
    ) -> Result<StoredRun, OutageError> {
        use temps_core::environment_address::{NO_ADDRESS_CHECK_STATUS, UNVERIFIED_CHECK_STATUS};
        let mut values: Vec<sea_orm::Value> = vec![
            monitor.id.into(),
            NO_ADDRESS_CHECK_STATUS.into(),
            UNVERIFIED_CHECK_STATUS.into(),
            i64::from(limit).into(),
        ];
        // Plain comparisons of `checked_at` with a value: only those let the
        // planner leave partitions out.
        let mut bounds = String::new();
        if let Some(check) = up_to {
            bounds.push_str("AND c.checked_at <= $5 AND (c.checked_at < $5 OR c.id <= $6) ");
            values.extend([check.checked_at.into(), check.id.into()]);
        }
        if let Some(since) = since {
            values.push(since.into());
            bounds.push_str(&format!("AND c.checked_at >= ${}", values.len()));
        }
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    r#"
                SELECT c.status, c.checked_subject
                FROM status_checks c
                WHERE c.monitor_id = $1
                  AND c.status NOT IN ($2, $3, 'not_applicable')
                  {bounds}
                  AND NOT EXISTS (
                      SELECT 1
                      FROM status_page_maintenance_monitors mm
                      JOIN status_page_maintenances m ON m.id = mm.maintenance_id
                      JOIN status_page_monitors spm
                        ON spm.status_page_id = m.status_page_id
                       AND spm.monitor_id = mm.monitor_id
                      WHERE mm.monitor_id = c.monitor_id
                        AND (m.cancelled_at IS NULL OR m.cancelled_at > c.checked_at)
                        AND m.starts_at <= c.checked_at
                        AND m.ends_at > c.checked_at
                  )
                ORDER BY c.checked_at DESC, c.id DESC
                LIMIT $4
                "#
                ),
                values,
            ))
            .await?;
        let subject = monitor.checked_subject();
        let mut failed: u32 = 0;
        for row in rows {
            let status: String = row.try_get("", "status")?;
            let checked: Option<i64> = row.try_get("", "checked_subject")?;
            if checked.is_some_and(|checked| checked != subject)
                || !MonitorStatus::from_str(&status).is_outage()
            {
                return Ok(StoredRun {
                    failed,
                    decided: true,
                });
            }
            failed = failed.saturating_add(1);
        }
        Ok(StoredRun {
            failed,
            decided: failed >= limit,
        })
    }

    /// Resolve a project's slug for display in human-facing notifications.
    /// Degrades gracefully to `project #{id}` if the lookup fails or the
    /// project no longer exists, rather than surfacing a raw numeric ID or
    /// failing the whole outage-notification path over a missing name.
    async fn project_slug(&self, project_id: i32) -> String {
        match projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(project)) => project.slug,
            Ok(None) => {
                warn!("Project {} not found while resolving slug", project_id);
                format!("project #{project_id}")
            }
            Err(e) => {
                warn!("Failed to look up project {} slug: {}", project_id, e);
                format!("project #{project_id}")
            }
        }
    }

    /// Process a new status check and detect state transitions. `check`
    /// is the saved check being judged, when there is one: the saved history
    /// is read up to it.
    pub async fn process_check(
        &self,
        monitor_id: i32,
        check: Option<SavedStatusCheck>,
        status: MonitorStatus,
        error_message: Option<String>,
    ) -> Result<Option<OutageEvent>, OutageError> {
        let now = Utc::now();

        // Get monitor details
        let monitor = status_monitors::Entity::find_by_id(monitor_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(OutageError::MonitorNotFound(monitor_id))?;

        // Final gate before anything reaches a user: `record_check`'s own
        // paused guard (in temps-status-page) and this one are two separate
        // reads with an unavoidable gap between them — a pause committing in
        // that narrow window could still get this far. This job is
        // dispatched async after that check (queue send + receive), which
        // only shrinks the reachable window further, but re-checking live
        // here — right before an incident/notification would actually be
        // created — is what makes an intentional pause never actually
        // produce a downtime alert, regardless of timing upstream. Treat a
        // check for a now-paused deployment as if it never happened: no
        // state transition, no incident, no notification.
        if self.is_deployment_paused(monitor.environment_id).await {
            debug!(
                "Monitor {} - deployment is paused, ignoring status check",
                monitor_id
            );
            return Ok(None);
        }

        // A scheduled maintenance window covers this monitor: the owner
        // announced the downtime, so it raises no incident, notification or
        // alarm, and the state machine does not move. When the window ends,
        // the next check is judged against the state from before it.
        if self.is_in_maintenance(monitor_id, now).await {
            debug!(
                monitor_id,
                "monitor is in a maintenance window, ignoring status check"
            );
            return Ok(None);
        }

        // Read before the lock: the first check of a monitor in this process
        // is judged against what an earlier one left open. A failed read
        // stores no state, so the next check tries again.
        let threshold = self.failure_threshold_of(&monitor);
        let known = self
            .monitor_states
            .read()
            .await
            .get(&monitor_id)
            .map(|state| state.status);
        let restored = if known.is_some() {
            None
        } else {
            self.restore_state(&monitor, status).await?
        };
        let outage_open = known
            .or(restored.as_ref().map(|state| state.status))
            .is_some_and(|status| status.is_outage());
        // Completions can go missing (a send that failed after the check was
        // saved, a lagging or restarted listener), and a missed one may have
        // been a failure or a success. The saved history is what proves the
        // failures came in a row, so a failed check of a monitor that waits
        // for several is judged on it. While an outage is open there is
        // nothing to confirm: the next success ends it, whatever the count.
        let stored_failures = if status.is_outage() && threshold > 1 && !outage_open {
            Some(
                self.stored_failures_in_a_row(&monitor, check, threshold)
                    .await?,
            )
        } else {
            None
        };

        let mut states = self.monitor_states.write().await;
        let previous_state = states.get(&monitor_id).cloned().or(restored);

        let (mut next, mut transition_from) = advance(previous_state.as_ref(), status, threshold);
        let previous_status = previous_state
            .as_ref()
            .map_or(MonitorStatus::Operational, |state| state.status);
        // While no outage is open, the saved history alone decides whether
        // this failure opens one, whatever the completions received so far.
        if let Some(stored) = stored_failures.filter(|_| !previous_status.is_outage()) {
            let opens = stored >= threshold;
            if !opens {
                debug!(
                    monitor_id,
                    stored, threshold, "the saved checks do not show enough failures in a row"
                );
            }
            next = MonitorState {
                status: if opens { status } else { previous_status },
                active_incident_id: None,
                consecutive_failures: stored,
                unresolved_alarm: if opens {
                    None
                } else {
                    previous_state
                        .as_ref()
                        .and_then(|state| state.unresolved_alarm)
                },
            };
            transition_from = opens.then_some(previous_status);
        }
        let event = transition_from.map(|previous_status| OutageEvent {
            monitor_id,
            monitor_name: monitor.name.clone(),
            project_id: monitor.project_id,
            // Filled in below, after the state lock is dropped.
            project_slug: String::new(),
            environment_id: monitor.environment_id,
            previous_status,
            current_status: next.status,
            error_message: error_message.clone(),
            incident_id: previous_state
                .as_ref()
                .and_then(|prev| prev.active_incident_id),
            occurred_at: now,
        });
        if transition_from.is_none() && status.is_outage() && !next.status.is_outage() {
            debug!(
                monitor_id,
                consecutive_failures = next.consecutive_failures,
                threshold,
                "failed check below the monitor's failure threshold, no outage yet"
            );
        }
        states.insert(monitor_id, next);

        drop(states);

        // Handle incident creation/resolution and notifications
        let mut event = event;
        if let Some(event) = event.as_mut() {
            event.project_slug = self.project_slug(event.project_id).await;
        }
        if let Some(ref event) = event {
            self.handle_outage_event(event).await?;
        }

        Ok(event)
    }

    /// Handle an outage event: create/resolve incidents, fire/resolve alarms, and send notifications
    async fn handle_outage_event(&self, event: &OutageEvent) -> Result<(), OutageError> {
        if event.current_status.is_outage() {
            // A plain re-check-then-insert still races: the read and the
            // write are two separate round-trips, and `pause_deployment`
            // could commit its state flip in the gap between them no matter
            // how close together they're placed in this function. Closing
            // that for real means the check and the incident insert have to
            // happen inside one transaction that also holds a Postgres
            // advisory lock keyed on the environment — `pause_deployment`
            // takes the SAME lock before flipping `deployments.state` to
            // "paused" (see its comment), so the two paths serialize: either
            // this transaction observes "paused" (because pause_deployment's
            // lock-holding write already committed) and drops the event, or
            // it runs first and pause_deployment blocks until this commits,
            // meaning the incident was correctly created for a deployment
            // that was genuinely still unpaused at that instant.
            let Some(environment_id) = event.environment_id else {
                // No environment to lock on — fall back to a live read; this
                // only affects monitors with no environment association.
                if self.is_deployment_paused(event.environment_id).await {
                    debug!(
                        "Monitor {} - deployment paused just before incident creation, dropping outage event",
                        event.monitor_id
                    );
                    return Ok(());
                }
                let incident_id = self.create_incident(event).await?;
                self.send_outage_notification(event, incident_id).await?;
                self.fire_outage_alarm(event).await;
                self.trigger_downtime_workflows(event).await;
                let mut states = self.monitor_states.write().await;
                if let Some(state) = states.get_mut(&event.monitor_id) {
                    state.active_incident_id = Some(incident_id);
                }
                return Ok(());
            };

            let txn = self.db.begin().await?;
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT pg_advisory_xact_lock($1)",
                [sea_orm::Value::BigInt(Some(environment_id as i64))],
            ))
            .await?;

            if Self::is_deployment_paused_conn(&txn, event.environment_id).await {
                txn.rollback().await?;
                debug!(
                    "Monitor {} - deployment paused just before incident creation, dropping outage event",
                    event.monitor_id
                );
                return Ok(());
            }

            // New outage - create incident, still holding the lock so no
            // pause can commit between the check above and this insert.
            let incident_id = Self::create_incident_conn(&txn, event).await?;
            txn.commit().await?;

            // The lock only covers the incident insert — sending the
            // notification, firing the alarm, and triggering workflows all
            // happen after releasing it, since those are external I/O
            // (webhook/email delivery, job queue send) that can't
            // reasonably sit inside a DB transaction, so there's no way to
            // hold this lock across them.
            //
            // Rather than re-guessing "is the deployment paused right now"
            // before each of those three calls (still just as racy a
            // read-then-act, only repeated three times), key off the
            // incident row itself: `pause_deployment` resolves every open
            // incident for the environment as part of its own locked
            // transaction (see its comment), so this incident's `status` is
            // the canonical, actively-maintained signal for "did a pause
            // land after I was created." Re-checking it live, right before
            // each side effect, is what actually catches a pause landing
            // mid-sequence (e.g. between the notification and the alarm),
            // not just one landing before the first of the three.
            if !self.incident_is_open(incident_id).await {
                debug!(
                    "Monitor {} - incident {} was resolved (deployment paused) before the \
                     notification could be sent; skipping",
                    event.monitor_id, incident_id
                );
                return Ok(());
            }
            self.send_outage_notification(event, incident_id).await?;

            if !self.incident_is_open(incident_id).await {
                debug!(
                    "Monitor {} - incident {} was resolved (deployment paused) after the \
                     notification but before the alarm; skipping",
                    event.monitor_id, incident_id
                );
                return Ok(());
            }
            self.fire_outage_alarm(event).await;

            if !self.incident_is_open(incident_id).await {
                debug!(
                    "Monitor {} - incident {} was resolved (deployment paused) after the alarm \
                     but before the workflow trigger; skipping",
                    event.monitor_id, incident_id
                );
                return Ok(());
            }
            self.trigger_downtime_workflows(event).await;

            // Update cached state with incident ID
            let mut states = self.monitor_states.write().await;
            if let Some(state) = states.get_mut(&event.monitor_id) {
                state.active_incident_id = Some(incident_id);
            }
        } else {
            // Recovery - resolve incident
            if let Some(incident_id) = event.incident_id {
                self.resolve_incident(incident_id).await?;
            }
            self.resolve_open_incidents(event.project_id, event.monitor_id)
                .await?;
            self.send_recovery_notification(event).await?;

            // Resolve outage alarms for this deployment
            self.resolve_outage_alarm(event).await;
        }

        Ok(())
    }

    /// Emit an AutopilotTrigger job for monitoring.downtime workflows.
    /// Failures here are logged but never fail the parent operation —
    /// workflow triggering is best-effort.
    async fn trigger_downtime_workflows(&self, event: &OutageEvent) {
        let queue = match &self.job_queue {
            Some(q) => q,
            None => return,
        };

        let job = Job::AutopilotTrigger(AutopilotTriggerJob {
            project_id: event.project_id,
            trigger_type: "monitoring_downtime".to_string(),
            trigger_source_id: Some(event.monitor_id),
            trigger_source_type: Some("status_monitor".to_string()),
            error_group_id: None,
        });

        if let Err(e) = queue.send(job).await {
            warn!(
                "Failed to enqueue monitoring.downtime workflow trigger for monitor {}: {}",
                event.monitor_id, e
            );
        } else {
            info!(
                "Enqueued monitoring.downtime workflow trigger for project {} monitor {}",
                event.project_id, event.monitor_id
            );
        }
    }

    /// Fire an alarm when an outage is detected
    async fn fire_outage_alarm(&self, event: &OutageEvent) {
        // Look up the environment to get the current deployment_id
        let environment_id = match event.environment_id {
            Some(id) => id,
            None => {
                debug!(
                    "No environment_id on outage event for monitor {}, skipping alarm",
                    event.monitor_id
                );
                return;
            }
        };

        let environment = match environments::Entity::find_by_id(environment_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(env)) => env,
            Ok(None) => {
                debug!("Environment {} not found, skipping alarm", environment_id);
                return;
            }
            Err(e) => {
                error!(
                    "Failed to query environment {} for alarm: {}",
                    environment_id, e
                );
                return;
            }
        };

        let deployment_id = match environment.current_deployment_id {
            Some(id) => id,
            None => {
                debug!(
                    "Environment {} has no current deployment, skipping alarm",
                    environment_id
                );
                return;
            }
        };

        let severity = match event.current_status {
            MonitorStatus::Down => AlarmSeverity::Critical,
            MonitorStatus::Degraded => AlarmSeverity::Warning,
            MonitorStatus::Operational => return, // shouldn't happen
        };

        let request = FireAlarmRequest {
            project_id: Some(event.project_id),
            environment_id: Some(environment_id),
            deployment_id: Some(deployment_id),
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::Outage,
            severity,
            title: format!(
                "{} is {}",
                event.monitor_name,
                event.current_status.as_str()
            ),
            message: format!(
                "Monitor '{}' status changed from {} to {}.{}",
                event.monitor_name,
                event.previous_status.as_str(),
                event.current_status.as_str(),
                event
                    .error_message
                    .as_ref()
                    .map(|m| format!("\n\n{}", m))
                    .unwrap_or_default()
            ),
            metadata: Some(serde_json::json!({
                "monitor_id": event.monitor_id,
                "monitor_name": event.monitor_name,
                "previous_status": event.previous_status.as_str(),
                "current_status": event.current_status.as_str(),
            })),
        };

        if let Err(e) = self.alarm_service.fire_alarm(request).await {
            error!(
                "Failed to fire outage alarm for monitor {}: {}",
                event.monitor_id, e
            );
        }
    }

    /// Create a new incident for an outage
    async fn create_incident(&self, event: &OutageEvent) -> Result<i32, OutageError> {
        Self::create_incident_conn(self.db.as_ref(), event).await
    }

    /// Same insert as [`Self::create_incident`], parameterized over the
    /// connection so [`Self::handle_outage_event`] can run it inside the same
    /// locked transaction as its pause re-check.
    async fn create_incident_conn<C: ConnectionTrait>(
        conn: &C,
        event: &OutageEvent,
    ) -> Result<i32, OutageError> {
        let severity = IncidentSeverity::from_status(event.current_status);

        let incident = status_incidents::ActiveModel {
            project_id: Set(event.project_id),
            environment_id: Set(event.environment_id),
            monitor_id: Set(Some(event.monitor_id)),
            title: Set(format!(
                "{} is {}",
                event.monitor_name,
                event.current_status.as_str()
            )),
            description: Set(event.error_message.clone()),
            severity: Set(severity.as_str().to_string()),
            status: Set("investigating".to_string()),
            started_at: Set(event.occurred_at),
            ..Default::default()
        };

        let result = incident.insert(conn).await?;
        info!(
            "Created incident {} for monitor {} ({})",
            result.id, event.monitor_id, event.monitor_name
        );

        Ok(result.id)
    }

    /// Resolve an existing incident
    /// Live check of whether an incident is still open (not `resolved`).
    /// `pause_deployment` resolves every open incident for an environment as
    /// part of its own locked transaction (see its comment), so this is the
    /// canonical way for `handle_outage_event` to notice a pause that landed
    /// after the incident was created, without re-guessing deployment pause
    /// state on every call. Missing incidents are treated as not-open —
    /// there's nothing left to alert about either way.
    async fn incident_is_open(&self, incident_id: i32) -> bool {
        status_incidents::Entity::find_by_id(incident_id)
            .one(self.db.as_ref())
            .await
            .ok()
            .flatten()
            .map(|i| i.status != "resolved")
            .unwrap_or(false)
    }

    async fn resolve_incident(&self, incident_id: i32) -> Result<(), OutageError> {
        let incident = status_incidents::Entity::find_by_id(incident_id)
            .one(self.db.as_ref())
            .await?;

        if let Some(incident) = incident {
            let mut active: status_incidents::ActiveModel = incident.into();
            active.status = Set("resolved".to_string());
            active.resolved_at = Set(Some(Utc::now()));
            active.update(self.db.as_ref()).await?;
            info!("Resolved incident {}", incident_id);
        }

        Ok(())
    }

    /// Send notification for an outage
    async fn send_outage_notification(
        &self,
        event: &OutageEvent,
        incident_id: i32,
    ) -> Result<(), OutageError> {
        let severity = IncidentSeverity::from_status(event.current_status);

        let notification = NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: format!(
                "🚨 {} is {}",
                event.monitor_name,
                event.current_status.as_str()
            ),
            message: format!(
                "Monitor '{}' status changed from {} to {}.\n\n{}",
                event.monitor_name,
                event.previous_status.as_str(),
                event.current_status.as_str(),
                event
                    .error_message
                    .as_deref()
                    .unwrap_or("No error details available.")
            ),
            notification_type: if event.current_status == MonitorStatus::Down {
                NotificationType::Error
            } else {
                NotificationType::Warning
            },
            priority: severity.to_priority(),
            severity: Some(severity.as_str().to_string()),
            timestamp: event.occurred_at,
            metadata: [
                ("monitor_id".to_string(), event.monitor_id.to_string()),
                ("monitor_name".to_string(), event.monitor_name.clone()),
                ("project_id".to_string(), event.project_id.to_string()),
                ("project_slug".to_string(), event.project_slug.clone()),
                ("incident_id".to_string(), incident_id.to_string()),
                (
                    "status".to_string(),
                    event.current_status.as_str().to_string(),
                ),
            ]
            .into_iter()
            .collect(),
            bypass_throttling: severity == IncidentSeverity::Critical,
            project_id: Some(event.project_id),
            environment_id: event.environment_id,
            source: Some(NotificationSource::Uptime),
            extra_sources: Vec::new(),
        };

        self.notification_service
            .send_notification(notification)
            .await
            .map_err(|e| OutageError::Notification {
                monitor_id: event.monitor_id,
                kind: "outage",
                reason: e.to_string(),
            })?;

        Ok(())
    }

    /// Send notification for a recovery
    async fn send_recovery_notification(&self, event: &OutageEvent) -> Result<(), OutageError> {
        let notification = NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: format!("✅ {} is back online", event.monitor_name),
            message: format!(
                "Monitor '{}' has recovered.\n\nPrevious status: {}\nCurrent status: {}{}",
                event.monitor_name,
                event.previous_status.as_str(),
                event.current_status.as_str(),
                event
                    .error_message
                    .as_ref()
                    .map(|note| format!("\n\n{note}"))
                    .unwrap_or_default()
            ),
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: event.occurred_at,
            metadata: [
                ("monitor_id".to_string(), event.monitor_id.to_string()),
                ("monitor_name".to_string(), event.monitor_name.clone()),
                ("project_id".to_string(), event.project_id.to_string()),
                ("project_slug".to_string(), event.project_slug.clone()),
                ("status".to_string(), "recovered".to_string()),
            ]
            .into_iter()
            .collect(),
            bypass_throttling: false,
            project_id: Some(event.project_id),
            environment_id: event.environment_id,
            source: Some(NotificationSource::Uptime),
            extra_sources: Vec::new(),
        };

        self.notification_service
            .send_notification(notification)
            .await
            .map_err(|e| OutageError::Notification {
                monitor_id: event.monitor_id,
                kind: "recovery",
                reason: e.to_string(),
            })?;

        Ok(())
    }

    /// Scan all active monitors and detect outages from recent checks.
    /// Also prunes cached state for monitors that are no longer active in the database,
    /// preventing unbounded growth of the in-memory state map.
    pub async fn scan_monitors(&self) -> Result<Vec<OutageEvent>, OutageError> {
        let monitors = status_monitors::Entity::find()
            .filter(status_monitors::Column::IsActive.eq(true))
            .all(self.db.as_ref())
            .await?;

        // Prune cached state for monitors that are no longer active
        let active_ids: std::collections::HashSet<i32> = monitors.iter().map(|m| m.id).collect();
        self.reviewed_unverified
            .write()
            .await
            .retain(|id, _| active_ids.contains(id));
        self.scanned_checks
            .write()
            .await
            .retain(|id, _| active_ids.contains(id));
        {
            let mut states = self.monitor_states.write().await;
            let before = states.len();
            states.retain(|id, _| active_ids.contains(id));
            let pruned = before - states.len();
            if pruned > 0 {
                debug!(
                    "Pruned {} stale monitor state entries ({} active)",
                    pruned,
                    states.len()
                );
            }
        }

        let mut events = Vec::new();

        for monitor in monitors {
            // Get the most recent check for this monitor
            let recent_check = status_checks::Entity::find()
                .filter(status_checks::Column::MonitorId.eq(monitor.id))
                .order_by(status_checks::Column::CheckedAt, Order::Desc)
                .one(self.db.as_ref())
                .await?;

            if let Some(check) = recent_check {
                // Nothing was probed (ADR 068 D4), or the probe said nothing
                // about the application; read as a status it would be
                // `operational`, which could resolve a real outage.
                if says_nothing(&check.status) {
                    self.review_unverified(monitor.id, &check.status, check.error_message)
                        .await;
                    continue;
                }
                // A scan reads the latest check, which may be the one the
                // previous scan judged: counting it again would open an
                // outage from one failed check repeated.
                if self.scanned_checks.read().await.get(&monitor.id) == Some(&check.id) {
                    continue;
                }
                let status = MonitorStatus::from_str(&check.status);
                let event = self
                    .process_check(
                        monitor.id,
                        Some(SavedStatusCheck {
                            id: check.id,
                            checked_at: check.checked_at,
                        }),
                        status,
                        check.error_message,
                    )
                    .await?;
                self.scanned_checks
                    .write()
                    .await
                    .insert(monitor.id, check.id);
                if let Some(event) = event {
                    events.push(event);
                }
            }
        }

        Ok(events)
    }

    /// Get all active incidents
    pub async fn get_active_incidents(&self) -> Result<Vec<status_incidents::Model>, OutageError> {
        let incidents = status_incidents::Entity::find()
            .filter(status_incidents::Column::Status.ne("resolved"))
            .order_by(status_incidents::Column::StartedAt, Order::Desc)
            .all(self.db.as_ref())
            .await?;

        Ok(incidents)
    }

    /// Get incidents for a specific project
    pub async fn get_project_incidents(
        &self,
        project_id: i32,
        include_resolved: bool,
    ) -> Result<Vec<status_incidents::Model>, OutageError> {
        let mut query = status_incidents::Entity::find()
            .filter(status_incidents::Column::ProjectId.eq(project_id));

        if !include_resolved {
            query = query.filter(status_incidents::Column::Status.ne("resolved"));
        }

        let incidents = query
            .order_by(status_incidents::Column::StartedAt, Order::Desc)
            .all(self.db.as_ref())
            .await?;

        Ok(incidents)
    }

    /// Get current status for all monitors
    pub async fn get_monitor_statuses(&self) -> HashMap<i32, MonitorStatus> {
        let states = self.monitor_states.read().await;
        states
            .iter()
            .map(|(id, state)| (*id, state.status))
            .collect()
    }

    /// Clear cached state for a monitor (e.g., when monitor is deleted)
    pub async fn clear_monitor_state(&self, monitor_id: i32) {
        self.monitor_states.write().await.remove(&monitor_id);
    }

    /// Retire HTTP state after an environment adopts a portless worker. No
    /// recovery notification is sent: no HTTP request proved the service healthy.
    async fn retire_http_monitor(&self, monitor_id: i32) -> Result<(), OutageError> {
        let txn = self.db.begin().await?;
        let monitor = status_monitors::Entity::find_by_id(monitor_id)
            .one(&txn)
            .await?
            .ok_or(OutageError::MonitorNotFound(monitor_id))?;
        let Some(environment_id) = monitor.environment_id else {
            return Ok(());
        };
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock($1)",
            [sea_orm::Value::BigInt(Some(i64::from(environment_id)))],
        ))
        .await?;
        // The row lock serializes retirement with deployment promotion. Delayed
        // retirement events must never reset a newer HTTP deployment's monitor.
        let environment = environments::Entity::find_by_id(environment_id)
            .lock_exclusive()
            .one(&txn)
            .await?;
        let Some(deployment_id) = environment.and_then(|env| env.current_deployment_id) else {
            return Ok(());
        };
        let applies = txn.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres, r#"
SELECT EXISTS (
  SELECT 1 FROM deployments d WHERE d.id = $1 AND d.static_dir_location IS NULL
    AND EXISTS (SELECT 1 FROM deployment_containers c WHERE c.deployment_id = d.id AND c.deleted_at IS NULL)
    AND NOT EXISTS (SELECT 1 FROM deployment_containers c WHERE c.deployment_id = d.id AND c.deleted_at IS NULL AND c.container_port IS NOT NULL)
) AS portless"#, [deployment_id.into()])).await?
            .map(|row| row.try_get::<bool>("", "portless")).transpose()?.unwrap_or(false);
        if !applies {
            return Ok(());
        }
        txn.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres, r#"
INSERT INTO status_checks (monitor_id, status, checked_at, error_message)
SELECT $1, 'unknown', now(), 'HTTP monitoring does not apply to a background worker'
WHERE NOT EXISTS (
  SELECT 1 FROM (SELECT status, error_message FROM status_checks WHERE monitor_id = $1 ORDER BY checked_at DESC, id DESC LIMIT 1) latest
  WHERE status = 'unknown' AND error_message = 'HTTP monitoring does not apply to a background worker'
)"#, [monitor_id.into()])).await?;
        txn.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "UPDATE status_incidents SET status = 'resolved', resolved_at = now(), updated_at = now() WHERE monitor_id = $1 AND status != 'resolved'",
            [monitor_id.into()])).await?;
        txn.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "UPDATE alarms SET status = 'resolved', resolved_at = now(), updated_at = now() WHERE environment_id = $1 AND alarm_type = 'outage' AND status IN ('firing', 'acknowledged') AND metadata->>'monitor_id' = $2",
            [sea_orm::Value::Int(Some(environment_id)), monitor_id.to_string().into()])).await?;
        txn.commit().await?;
        self.clear_monitor_state(monitor_id).await;
        debug!(
            monitor_id,
            environment_id, "Retired HTTP monitor state for background worker"
        );
        Ok(())
    }

    /// After an unverified check, resolve what only such checks opened. Best
    /// effort: a failure is logged and the next check tries again.
    async fn review_unverified(&self, monitor_id: i32, status: &str, reason: Option<String>) {
        if status != temps_core::environment_address::UNVERIFIED_CHECK_STATUS {
            return;
        }
        let Some(reason) = reason else { return };
        if let Err(error) = self.resolve_never_shown_down(monitor_id, &reason).await {
            error!(
                monitor_id,
                %error,
                "Failed to resolve what was open for an unverified monitor"
            );
        }
    }

    /// Start event-driven outage detection by listening to StatusCheckCompleted jobs
    /// This is the primary method for detecting outages in real-time.
    pub async fn start_monitoring(self: Arc<Self>, mut job_receiver: Box<dyn JobReceiver>) {
        info!("Starting event-driven outage detection (listening to StatusCheckCompleted jobs)");

        loop {
            match job_receiver.recv().await {
                Ok(Job::StatusCheckCompleted(job)) => {
                    debug!(
                        "Received StatusCheckCompleted job for monitor {} with status {}",
                        job.monitor_id, job.status
                    );

                    if job.status == "not_applicable" {
                        if let Err(error) = self.retire_http_monitor(job.monitor_id).await {
                            error!(monitor_id = job.monitor_id, reason = %error, "Failed to retire HTTP monitor state");
                        }
                        continue;
                    }
                    // ADR 068 D4: nothing was probed because nobody can
                    // reach the environment, or Temps could not verify the
                    // application. Neither an outage nor a recovery: an open
                    // incident stays as it was, unless it was opened only by
                    // checks that were no outage either.
                    if says_nothing(&job.status) {
                        debug!(
                            monitor_id = job.monitor_id,
                            status = %job.status,
                            "check says nothing about the application; outage state unchanged"
                        );
                        self.review_unverified(job.monitor_id, &job.status, job.error_message)
                            .await;
                        continue;
                    }
                    let status = MonitorStatus::from_str(&job.status);
                    match self
                        .process_check(job.monitor_id, job.check, status, job.error_message)
                        .await
                    {
                        Ok(Some(event)) => {
                            if event.current_status.is_outage() {
                                warn!(
                                    "Monitor {} ({}) is {} - outage detected",
                                    event.monitor_name,
                                    event.monitor_id,
                                    event.current_status.as_str()
                                );
                            } else {
                                info!(
                                    "Monitor {} ({}) recovered - back online",
                                    event.monitor_name, event.monitor_id
                                );
                            }
                        }
                        Ok(None) => {
                            // No state change, no action needed
                            debug!("Monitor {} - no state change", job.monitor_id);
                        }
                        Err(e) => {
                            error!(
                                "Failed to process status check for monitor {}: {:?}",
                                job.monitor_id, e
                            );
                        }
                    }
                }
                Ok(_) => {
                    // Ignore other job types
                }
                Err(e) => {
                    error!("Error receiving job in outage detection service: {:?}", e);
                    // Nothing to forget: a missed completion is still in the
                    // saved history, which counts the failures in a row.
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// Scan all monitors - this is now a fallback/diagnostic method
    /// The primary detection method is event-driven via start_monitoring()
    pub async fn start_monitoring_fallback(self: Arc<Self>, scan_interval_secs: u64) {
        info!(
            "Starting fallback outage detection with polling (interval: {}s)",
            scan_interval_secs
        );

        loop {
            match self.scan_monitors().await {
                Ok(events) => {
                    if !events.is_empty() {
                        info!("Outage scan detected {} state changes", events.len());
                        for event in &events {
                            if event.current_status.is_outage() {
                                warn!(
                                    "Monitor {} ({}) is {}",
                                    event.monitor_name,
                                    event.monitor_id,
                                    event.current_status.as_str()
                                );
                            } else {
                                info!(
                                    "Monitor {} ({}) recovered",
                                    event.monitor_name, event.monitor_id
                                );
                            }
                        }
                    } else {
                        debug!("Outage scan completed, no state changes detected");
                    }
                }
                Err(e) => {
                    error!("Outage scan failed: {}", e);
                }
            }

            tokio::time::sleep(tokio::time::Duration::from_secs(scan_interval_secs)).await;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::alarm_service::AlarmService;
    use async_trait::async_trait;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::atomic::{AtomicU32, Ordering};
    use temps_core::jobs::QueueError;
    use temps_core::notifications::{EmailMessage, NotificationData, NotificationError};

    struct NoopNotificationService;

    #[async_trait]
    impl NotificationService for NoopNotificationService {
        async fn send_notification(
            &self,
            _notification: NotificationData,
        ) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(false)
        }
    }

    pub(super) struct NoopJobQueue;

    #[async_trait]
    impl temps_core::JobQueue for NoopJobQueue {
        async fn send(&self, _job: Job) -> Result<(), QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed in tests")
        }
    }

    fn create_test_alarm_service(db: Arc<DatabaseConnection>) -> Arc<AlarmService> {
        Arc::new(AlarmService::new(
            db,
            Arc::new(NoopNotificationService),
            Arc::new(NoopJobQueue),
        ))
    }

    #[tokio::test]
    async fn health_probe_retirement_clears_stale_http_incidents_and_old_deployment_alarms() {
        use sea_orm::{MockExecResult, Value};
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_status_monitor_model(1, Some(1))]])
                .append_query_results([vec![make_environment_model(1, Some(10))]])
                .append_query_results([[std::collections::BTreeMap::from([(
                    "portless",
                    Value::Bool(Some(true)),
                )])]])
                .append_exec_results((0..4).map(|_| MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }))
                .into_connection(),
        );
        let notifications = Arc::new(TrackingNotificationService::new());
        let service = OutageDetectionService::new(
            db.clone(),
            notifications.clone(),
            create_test_alarm_service(db.clone()),
        );
        service.monitor_states.write().await.insert(
            1,
            MonitorState {
                status: MonitorStatus::Down,
                active_incident_id: Some(42),
                consecutive_failures: 3,
                unresolved_alarm: None,
            },
        );
        service.retire_http_monitor(1).await.unwrap();
        assert!(service.get_monitor_statuses().await.is_empty());
        assert_eq!(
            notifications.send_count(),
            0,
            "retirement must not claim HTTP recovery"
        );
        drop(service);
        let sql = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(sql.contains("'unknown'"));
        assert!(sql.contains("UPDATE status_incidents"));
        assert!(sql.contains("UPDATE alarms"));
        assert!(sql.contains("metadata->>'monitor_id'"));
        assert!(
            !sql.contains("deployment_id = $"),
            "old deployment alarms must also retire"
        );
        assert!(
            sql.contains("WHERE NOT EXISTS"),
            "repeated retirement must not append duplicate unknown checks"
        );
        assert!(!sql.contains("'operational'"));
    }

    #[tokio::test]
    async fn health_probe_delayed_retirement_does_not_clear_a_new_http_deployment() {
        use sea_orm::{MockExecResult, Value};
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_status_monitor_model(1, Some(1))]])
                .append_query_results([vec![make_environment_model(1, Some(20))]])
                .append_query_results([[std::collections::BTreeMap::from([(
                    "portless",
                    Value::Bool(Some(false)),
                )])]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = OutageDetectionService::new(
            db.clone(),
            Arc::new(NoopNotificationService),
            create_test_alarm_service(db.clone()),
        );
        service.retire_http_monitor(1).await.unwrap();
        drop(service);
        let sql = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(!sql.contains("UPDATE status_incidents"));
        assert!(!sql.contains("UPDATE alarms"));
        assert!(!sql.contains("INSERT"));
    }

    #[test]
    fn test_monitor_status_parsing() {
        assert_eq!(
            MonitorStatus::from_str("operational"),
            MonitorStatus::Operational
        );
        assert_eq!(MonitorStatus::from_str("degraded"), MonitorStatus::Degraded);
        assert_eq!(
            MonitorStatus::from_str("partial_outage"),
            MonitorStatus::Degraded
        );
        assert_eq!(MonitorStatus::from_str("down"), MonitorStatus::Down);
        assert_eq!(MonitorStatus::from_str("major_outage"), MonitorStatus::Down);
        assert_eq!(
            MonitorStatus::from_str("OPERATIONAL"),
            MonitorStatus::Operational
        );
        assert_eq!(
            MonitorStatus::from_str("unknown"),
            MonitorStatus::Operational
        );
    }

    #[test]
    fn test_monitor_status_is_outage() {
        assert!(!MonitorStatus::Operational.is_outage());
        assert!(MonitorStatus::Degraded.is_outage());
        assert!(MonitorStatus::Down.is_outage());
    }

    #[test]
    fn test_incident_severity_from_status() {
        assert_eq!(
            IncidentSeverity::from_status(MonitorStatus::Degraded),
            IncidentSeverity::Minor
        );
        assert_eq!(
            IncidentSeverity::from_status(MonitorStatus::Down),
            IncidentSeverity::Major
        );
    }

    #[test]
    fn test_incident_severity_priority() {
        assert!(matches!(
            IncidentSeverity::Minor.to_priority(),
            NotificationPriority::Normal
        ));
        assert!(matches!(
            IncidentSeverity::Major.to_priority(),
            NotificationPriority::High
        ));
        assert!(matches!(
            IncidentSeverity::Critical.to_priority(),
            NotificationPriority::Critical
        ));
    }

    #[tokio::test]
    async fn test_clear_monitor_state() {
        let db = Arc::new(sea_orm::Database::connect("sqlite::memory:").await.unwrap());
        let alarm_service = create_test_alarm_service(db.clone());
        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        // Manually insert some monitor states
        {
            let mut states = service.monitor_states.write().await;
            states.insert(
                1,
                MonitorState {
                    status: MonitorStatus::Operational,
                    active_incident_id: None,
                    consecutive_failures: 0,
                    unresolved_alarm: None,
                },
            );
            states.insert(
                2,
                MonitorState {
                    status: MonitorStatus::Down,
                    active_incident_id: Some(42),
                    consecutive_failures: 5,
                    unresolved_alarm: None,
                },
            );
            states.insert(
                3,
                MonitorState {
                    status: MonitorStatus::Degraded,
                    active_incident_id: None,
                    consecutive_failures: 1,
                    unresolved_alarm: None,
                },
            );
        }

        // Verify initial state
        {
            let states = service.monitor_states.read().await;
            assert_eq!(states.len(), 3);
        }

        // Clear monitor 2
        service.clear_monitor_state(2).await;

        {
            let states = service.monitor_states.read().await;
            assert_eq!(states.len(), 2);
            assert!(!states.contains_key(&2), "Monitor 2 should be removed");
            assert!(states.contains_key(&1), "Monitor 1 should remain");
            assert!(states.contains_key(&3), "Monitor 3 should remain");
        }

        // Clear non-existent monitor — should not panic
        service.clear_monitor_state(999).await;

        {
            let states = service.monitor_states.read().await;
            assert_eq!(states.len(), 2, "No change for non-existent monitor");
        }
    }

    #[tokio::test]
    async fn test_get_monitor_statuses() {
        let db = Arc::new(sea_orm::Database::connect("sqlite::memory:").await.unwrap());
        let alarm_service = create_test_alarm_service(db.clone());
        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        // Empty initially
        let statuses = service.get_monitor_statuses().await;
        assert!(statuses.is_empty());

        // Insert states
        {
            let mut states = service.monitor_states.write().await;
            states.insert(
                10,
                MonitorState {
                    status: MonitorStatus::Operational,
                    active_incident_id: None,
                    consecutive_failures: 0,
                    unresolved_alarm: None,
                },
            );
            states.insert(
                20,
                MonitorState {
                    status: MonitorStatus::Down,
                    active_incident_id: Some(1),
                    consecutive_failures: 3,
                    unresolved_alarm: None,
                },
            );
        }

        let statuses = service.get_monitor_statuses().await;
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[&10], MonitorStatus::Operational);
        assert_eq!(statuses[&20], MonitorStatus::Down);
    }

    #[test]
    fn test_monitor_state_struct() {
        let state = MonitorState {
            status: MonitorStatus::Down,
            active_incident_id: Some(42),
            consecutive_failures: 3,
            unresolved_alarm: None,
        };

        assert!(state.status.is_outage());
        assert_eq!(state.active_incident_id, Some(42));
        assert_eq!(state.consecutive_failures, 3);
    }

    /// Feeds checks through `advance` and returns the transitions it reports.
    fn transitions(
        threshold: u32,
        checks: &[MonitorStatus],
    ) -> Vec<Option<(MonitorStatus, MonitorStatus)>> {
        let mut state: Option<MonitorState> = None;
        checks
            .iter()
            .map(|checked| {
                let (next, from) = advance(state.as_ref(), *checked, threshold);
                let reported = from.map(|from| (from, next.status));
                state = Some(next);
                reported
            })
            .collect()
    }

    #[test]
    fn below_the_threshold_failed_checks_open_no_outage_and_the_nth_does() {
        use MonitorStatus::{Down, Operational};
        for threshold in 2..=5u32 {
            let mut checks = vec![Operational];
            checks.extend(std::iter::repeat_n(Down, threshold as usize));
            let reported = transitions(threshold, &checks);
            let (last, before) = reported.split_last().unwrap();
            assert!(
                before.iter().all(Option::is_none),
                "{threshold}: {reported:?}"
            );
            assert_eq!(*last, Some((Operational, Down)), "threshold {threshold}");
        }
    }

    #[test]
    fn a_success_between_failed_checks_resets_the_count() {
        use MonitorStatus::{Degraded, Down, Operational};
        let reported = transitions(
            3,
            &[
                Down,
                Down,
                Operational,
                Down,
                Degraded,
                Operational,
                Down,
                Down,
            ],
        );
        assert!(reported.iter().all(Option::is_none), "{reported:?}");
        let reported = transitions(3, &[Down, Operational, Down, Down, Degraded]);
        assert_eq!(reported[4], Some((Operational, Degraded)), "{reported:?}");
    }

    #[test]
    fn a_recovery_is_reported_once_and_a_new_outage_counts_again() {
        use MonitorStatus::{Down, Operational};
        let reported = transitions(2, &[Down, Down, Down, Operational, Operational, Down, Down]);
        assert_eq!(
            reported,
            vec![
                None,
                Some((Operational, Down)),
                None,
                Some((Down, Operational)),
                None,
                None,
                Some((Operational, Down)),
            ]
        );
    }

    #[test]
    fn a_threshold_of_one_reports_what_every_check_reported_before() {
        use MonitorStatus::{Degraded, Down, Operational};
        let reported = transitions(
            1,
            &[Down, Down, Degraded, Operational, Degraded, Operational],
        );
        assert_eq!(
            reported,
            vec![
                Some((Operational, Down)),
                None,
                Some((Down, Degraded)),
                Some((Degraded, Operational)),
                Some((Operational, Degraded)),
                Some((Degraded, Operational)),
            ]
        );
    }

    #[test]
    fn an_alarm_left_firing_is_recovered_by_the_next_success_whatever_the_count() {
        use MonitorStatus::{Degraded, Down, Operational};
        let left = MonitorState {
            consecutive_failures: 2,
            unresolved_alarm: Some(Degraded),
            ..MonitorState::OPERATIONAL
        };
        // Failures below the threshold keep the alarm waiting for its recovery.
        let (below, from) = advance(
            Some(&MonitorState {
                consecutive_failures: 0,
                ..left.clone()
            }),
            Down,
            3,
        );
        assert_eq!(from, None);
        assert_eq!(below.unresolved_alarm, Some(Degraded));
        let (recovered, from) = advance(Some(&below), Operational, 3);
        assert_eq!(from, Some(Degraded));
        assert_eq!(recovered.status, Operational);
        assert_eq!(recovered.unresolved_alarm, None);
        // Recovered once: the next success reports nothing.
        assert_eq!(advance(Some(&recovered), Operational, 3).1, None);
        // An outage that opens takes the alarm over; its recovery resolves it.
        let (opened, from) = advance(Some(&left), Down, 3);
        assert_eq!(from, Some(Operational));
        assert_eq!(opened.status, Down);
        assert_eq!(opened.unresolved_alarm, None);
    }

    #[test]
    fn an_open_outage_keeps_its_incident_until_it_recovers() {
        let open = MonitorState {
            status: MonitorStatus::Down,
            active_incident_id: Some(42),
            consecutive_failures: 3,
            unresolved_alarm: None,
        };
        let (next, from) = advance(Some(&open), MonitorStatus::Degraded, 3);
        assert_eq!(from, Some(MonitorStatus::Down));
        assert_eq!(next.active_incident_id, Some(42));
        let (next, from) = advance(Some(&next), MonitorStatus::Operational, 3);
        assert_eq!(from, Some(MonitorStatus::Degraded));
        assert_eq!(next.active_incident_id, None);
        assert_eq!(next.consecutive_failures, 0);
    }

    #[test]
    fn the_monitor_threshold_overrides_the_service_default() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = OutageDetectionService::new(
            db.clone(),
            Arc::new(NoopNotificationService),
            create_test_alarm_service(db),
        );
        let mut monitor = make_status_monitor_model(1, Some(1));
        assert_eq!(service.failure_threshold_of(&monitor), 1, "today's default");
        monitor.failure_threshold = Some(3);
        assert_eq!(service.failure_threshold_of(&monitor), 3);
        monitor.failure_threshold = Some(0);
        assert_eq!(
            service.failure_threshold_of(&monitor),
            1,
            "an invalid value is ignored"
        );
        let service = service.with_failure_threshold(0);
        monitor.failure_threshold = None;
        assert_eq!(service.failure_threshold_of(&monitor), 1, "never below one");
    }

    #[test]
    fn test_outage_error_display() {
        let db_err =
            OutageError::Database(sea_orm::DbErr::Custom("connection refused".to_string()));
        assert_eq!(
            db_err.to_string(),
            "Database error: Custom Error: connection refused"
        );

        let not_found = OutageError::MonitorNotFound(42);
        assert_eq!(not_found.to_string(), "Monitor not found: 42");

        let notif_err = OutageError::Notification {
            monitor_id: 42,
            kind: "recovery",
            reason: "timeout".to_string(),
        };
        assert_eq!(
            notif_err.to_string(),
            "Failed to send the recovery notification for monitor 42: timeout"
        );
    }

    // ── Alarm bridge tests ────────────────────────────────────────────

    /// Notification service that tracks send count
    struct TrackingNotificationService {
        send_count: AtomicU32,
    }

    impl TrackingNotificationService {
        fn new() -> Self {
            Self {
                send_count: AtomicU32::new(0),
            }
        }

        fn send_count(&self) -> u32 {
            self.send_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl NotificationService for TrackingNotificationService {
        async fn send_notification(
            &self,
            _notification: NotificationData,
        ) -> Result<(), NotificationError> {
            self.send_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }

    struct TrackingJobQueue {
        send_count: AtomicU32,
    }

    impl TrackingJobQueue {
        fn new() -> Self {
            Self {
                send_count: AtomicU32::new(0),
            }
        }

        fn send_count(&self) -> u32 {
            self.send_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl temps_core::JobQueue for TrackingJobQueue {
        async fn send(&self, _job: Job) -> Result<(), QueueError> {
            self.send_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed in tests")
        }
    }

    fn make_environment_model(id: i32, current_deployment_id: Option<i32>) -> environments::Model {
        use temps_entities::upstream_config::UpstreamList;
        environments::Model {
            id,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "prod".to_string(),
            last_deployment: None,
            host: "example.com".to_string(),
            upstreams: UpstreamList::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            project_id: 1,
            current_deployment_id,
            branch: None,
            deleted_at: None,
            deployment_config: None,
            is_preview: false,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        }
    }

    pub(crate) fn make_project_model(id: i32, slug: &str) -> temps_entities::projects::Model {
        let now = Utc::now();
        temps_entities::projects::Model {
            id,
            image_retention_hours: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            cloud_telemetry_fidelity:
                temps_entities::cloud_telemetry_fidelity::CloudTelemetryFidelity::Metered,
            cloud_telemetry_write_mode:
                temps_entities::cloud_telemetry_write_mode::CloudTelemetryWriteMode::Local,
            cloud_analytics_write_mode:
                temps_entities::cloud_analytics_write_mode::CloudAnalyticsWriteMode::Local,
            analytics_identity_mode: Default::default(),
            instantiation_token: None,
            cloud_telemetry_attribute_allowlist: Vec::new(),
            name: slug.to_string(),
            slug: slug.to_string(),
            template_slug: None,
            repo_name: "repo".to_string(),
            repo_owner: "owner".to_string(),
            directory: "/".to_string(),
            pull_only_root_directory: false,
            main_branch: "main".to_string(),
            preset: temps_entities::preset::Preset::Astro,
            preset_config: None,
            deployment_config: None,
            error_source_context_enabled: false,
            vulnerability_scanning_enabled: false,
            error_source_root: None,
            enable_preview_environments: false,
            preview_envs_on_demand: false,
            preview_envs_idle_timeout_seconds: 300,
            preview_envs_wake_timeout_seconds: 30,
            created_at: now,
            updated_at: now,
            is_deleted: false,
            deleted_at: None,
            last_deployment: None,
            is_public_repo: false,
            git_url: None,
            git_provider_connection_id: None,
            gitlab_webhook_id: None,
            gitlab_webhook_signing_token: None,
            gitea_webhook_signing_token: None,
            github_webhook_id: None,
            github_webhook_signing_token: None,
            bitbucket_webhook_token: None,
            bitbucket_webhook_hook_id: None,
            generic_webhook_token: None,
            attack_mode: false,
            shield_mode: "log".to_string(),
            ai_alert_summaries_enabled: None,
            ai_api_traffic_summary_enabled: None,
            allow_alternate_sources: None,
            hosting: Default::default(),
            ai_debug_chat_enabled: None,
            ai_write_actions_enabled: false,
            source_type: temps_entities::source_type::SourceType::Git,
            project_type: temps_entities::types::ProjectType::Server,
            service_template: None,
            cross_project_trace_sharing: true,
            serves_own_temps_api: false,
            allowed_capabilities: Vec::new(),
            read_only_root_paths: None,
            refuse_root_images: false,
            identical_build_mode: Default::default(),
            identical_build_scope: Default::default(),
        }
    }

    fn make_deployment_model(id: i32, state: &str) -> temps_entities::deployments::Model {
        temps_entities::deployments::Model {
            id,
            project_id: 1,
            environment_id: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            slug: format!("deploy-{id}"),
            state: state.to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: None,
            finished_at: None,
            context_vars: None,
            branch_ref: None,
            tag_ref: None,
            commit_sha: None,
            commit_message: None,
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: None,
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            resolved_image: None,
        }
    }

    pub(super) fn make_status_monitor_model(
        id: i32,
        environment_id: Option<i32>,
    ) -> status_monitors::Model {
        status_monitors::Model {
            id,
            project_id: 1,
            environment_id,
            name: "API Health".to_string(),
            monitor_type: "web".to_string(),
            check_path: None,
            check_path_revision: 0,
            check_interval_seconds: 60,
            is_active: true,
            is_managed: false,
            next_check_at: None,
            check_kind: "environment".to_string(),
            target: None,
            check_spec: None,
            request_encrypted: None,
            probe_from_nodes: false,
            location_results: None,
            accepted_statuses: None,
            failure_threshold: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn make_alarm_model(id: i32, alarm_type: &str, status: &str) -> temps_entities::alarms::Model {
        temps_entities::alarms::Model {
            id,
            project_id: Some(1),
            environment_id: Some(1),
            deployment_id: Some(10),
            container_id: None,
            service_id: None,
            alarm_type: alarm_type.to_string(),
            severity: "critical".to_string(),
            status: status.to_string(),
            title: "Outage alarm".to_string(),
            message: None,
            metadata: None,
            fired_at: Utc::now(),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn make_outage_event(
        environment_id: Option<i32>,
        current_status: MonitorStatus,
        previous_status: MonitorStatus,
    ) -> OutageEvent {
        OutageEvent {
            monitor_id: 1,
            monitor_name: "API Health".to_string(),
            project_id: 1,
            project_slug: "api-health-project".to_string(),
            environment_id,
            previous_status,
            current_status,
            error_message: Some("Connection timeout".to_string()),
            incident_id: Some(42),
            occurred_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn a_check_that_says_nothing_is_neither_up_nor_down_in_the_scan() {
        use temps_core::environment_address::{NO_ADDRESS_CHECK_STATUS, UNVERIFIED_CHECK_STATUS};
        for recorded in [NO_ADDRESS_CHECK_STATUS, UNVERIFIED_CHECK_STATUS] {
            let check = temps_entities::status_checks::Model {
                id: 1,
                checked_at: Utc::now(),
                monitor_id: 3,
                status: recorded.to_string(),
                response_time_ms: None,
                error_message: Some("Nothing to check".to_string()),
                http_status: None,
                checked_subject: None,
                created_at: Utc::now(),
            };
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![make_status_monitor_model(3, Some(1))]])
                    .append_query_results([vec![check]])
                    .into_connection(),
            );
            let alarm_service = Arc::new(AlarmService::new(
                db.clone(),
                Arc::new(NoopNotificationService),
                Arc::new(NoopJobQueue),
            ));
            let service = OutageDetectionService::new(
                db.clone(),
                Arc::new(NoopNotificationService),
                alarm_service,
            );
            // It was down before.
            service.monitor_states.write().await.insert(
                3,
                MonitorState {
                    status: MonitorStatus::Down,
                    active_incident_id: Some(42),
                    consecutive_failures: 3,
                    unresolved_alarm: None,
                },
            );

            let events = service.scan_monitors().await.unwrap();

            assert!(events.is_empty(), "{events:?}");
            assert_eq!(
                service.get_monitor_statuses().await.get(&3),
                Some(&MonitorStatus::Down),
                "{recorded} does not resolve the outage"
            );
        }
    }

    /// The same for the event the checker emits: nothing is read or written.
    #[tokio::test]
    async fn an_event_that_says_nothing_about_the_application_is_ignored() {
        struct OneJob(Option<Job>);
        #[async_trait]
        impl JobReceiver for OneJob {
            async fn recv(&mut self) -> Result<Job, temps_core::QueueError> {
                match self.0.take() {
                    Some(job) => Ok(job),
                    None => std::future::pending().await,
                }
            }
        }
        use temps_core::environment_address::{NO_ADDRESS_CHECK_STATUS, UNVERIFIED_CHECK_STATUS};
        for recorded in [NO_ADDRESS_CHECK_STATUS, UNVERIFIED_CHECK_STATUS] {
            let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
            let service = Arc::new(OutageDetectionService::new(
                db.clone(),
                Arc::new(NoopNotificationService),
                Arc::new(AlarmService::new(
                    db.clone(),
                    Arc::new(NoopNotificationService),
                    Arc::new(NoopJobQueue),
                )),
            ));
            service.monitor_states.write().await.insert(
                3,
                MonitorState {
                    status: MonitorStatus::Down,
                    active_incident_id: Some(42),
                    consecutive_failures: 3,
                    unresolved_alarm: None,
                },
            );
            let job = Job::StatusCheckCompleted(temps_core::StatusCheckCompletedJob {
                monitor_id: 3,
                status: recorded.to_string(),
                error_message: Some("Temps answered".to_string()),
                check: None,
            });
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                service
                    .clone()
                    .start_monitoring(Box::new(OneJob(Some(job)))),
            )
            .await;
            assert_eq!(
                service.get_monitor_statuses().await.get(&3),
                Some(&MonitorStatus::Down)
            );
            drop(service);
            let log = Arc::try_unwrap(db)
                .expect("only holder")
                .into_transaction_log();
            // An unverified check may look for what only such checks opened,
            // which is `upgrade_tests`' subject; it writes nothing here.
            let log = format!("{log:?}");
            assert!(
                !log.contains("INSERT") && !log.contains("UPDATE"),
                "{recorded}: {log}"
            );
        }
    }

    #[tokio::test]
    async fn test_fire_outage_alarm_creates_alarm_for_down_status() {
        let alarm_model = make_alarm_model(1, "outage", "firing");

        // Mock DB: environment lookup + cooldown check + alarm insert
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // Environment lookup
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            // Cooldown count query
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            // Alarm insert result
            .append_query_results(vec![vec![alarm_model]])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        let event = make_outage_event(Some(1), MonitorStatus::Down, MonitorStatus::Operational);
        service.fire_outage_alarm(&event).await;

        // AlarmService should have sent notification + job
        assert_eq!(notification_service.send_count(), 1);
        assert_eq!(job_queue.send_count(), 1);
    }

    #[tokio::test]
    async fn test_fire_outage_alarm_skips_when_no_environment_id() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        // No environment_id => skip alarm
        let event = make_outage_event(None, MonitorStatus::Down, MonitorStatus::Operational);
        service.fire_outage_alarm(&event).await;

        assert_eq!(
            notification_service.send_count(),
            0,
            "No alarm should be fired without environment_id"
        );
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_fire_outage_alarm_skips_when_no_current_deployment() {
        // Environment exists but has no current_deployment_id
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_environment_model(1, None)]])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        let event = make_outage_event(Some(1), MonitorStatus::Down, MonitorStatus::Operational);
        service.fire_outage_alarm(&event).await;

        assert_eq!(
            notification_service.send_count(),
            0,
            "No alarm without current deployment"
        );
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_fire_outage_alarm_skips_operational_status() {
        // Even if somehow called with Operational status, should return early
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        let event = make_outage_event(Some(1), MonitorStatus::Operational, MonitorStatus::Down);
        service.fire_outage_alarm(&event).await;

        assert_eq!(
            notification_service.send_count(),
            0,
            "No alarm for operational status"
        );
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_resolve_outage_alarm_resolves_firing_alarms() {
        let alarm = make_alarm_model(1, "outage", "firing");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // The guarded UPDATE ... RETURNING
            .append_query_results(vec![vec![alarm]])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        let event = make_outage_event(Some(1), MonitorStatus::Operational, MonitorStatus::Down);
        service.resolve_outage_alarm(&event).await;

        // The recovery notification is the one message; the job still goes out.
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 1);
    }

    #[tokio::test]
    async fn test_resolve_outage_alarm_noop_when_no_firing_alarms() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::alarms::Model>::new()])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service =
            OutageDetectionService::new(db, Arc::new(NoopNotificationService), alarm_service);

        let event = make_outage_event(Some(1), MonitorStatus::Operational, MonitorStatus::Down);
        service.resolve_outage_alarm(&event).await;

        assert_eq!(
            notification_service.send_count(),
            0,
            "No notifications when no alarms to resolve"
        );
        assert_eq!(job_queue.send_count(), 0);
    }

    /// Final-gate regression test: `process_check` is what `StatusCheckCompleted`
    /// jobs are dispatched to (async, after `record_check`'s own paused
    /// guard already ran) and it's the layer that actually creates an
    /// incident and sends a notification. Even if a pause commits in the
    /// narrow gap between that upstream guard and its DB insert, this must
    /// still refuse to turn a "down" status check for a paused deployment
    /// into a real incident/notification.
    #[tokio::test]
    async fn test_process_check_skips_paused_deployment() {
        let monitor = make_status_monitor_model(1, Some(1));

        // Query order: monitor lookup, then is_deployment_paused's
        // environment lookup, then its deployment lookup (paused). No
        // further queries (no incident creation, no alarm/notification
        // machinery) should happen after that.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![monitor]])
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            .append_query_results(vec![vec![make_deployment_model(10, "paused")]])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service = OutageDetectionService::new(db, notification_service.clone(), alarm_service);

        let result = service
            .process_check(
                1,
                None,
                MonitorStatus::Down,
                Some("Connection refused".to_string()),
            )
            .await
            .unwrap();

        assert!(
            result.is_none(),
            "a status check for a paused deployment must not produce an outage event"
        );
        assert_eq!(
            notification_service.send_count(),
            0,
            "no notification for an intentional pause"
        );
        assert_eq!(job_queue.send_count(), 0);
    }

    fn maintenance_row(covered: bool) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        std::collections::BTreeMap::from([("covered", sea_orm::Value::Bool(Some(covered)))])
    }

    /// A check for a monitor in a scheduled maintenance window (ADR 108 D2)
    /// is dropped before the state machine: no outage event, incident,
    /// notification or alarm, and the state from before the window is kept.
    #[tokio::test]
    async fn test_process_check_skips_monitor_in_maintenance() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_status_monitor_model(1, Some(1))]])
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            .append_query_results(vec![vec![make_deployment_model(10, "running")]])
            .append_query_results(vec![vec![maintenance_row(true)]])
            .into_connection();
        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));
        let service =
            OutageDetectionService::new(db.clone(), notification_service.clone(), alarm_service);
        service.monitor_states.write().await.insert(
            1,
            MonitorState {
                status: MonitorStatus::Operational,
                active_incident_id: None,
                consecutive_failures: 0,
                unresolved_alarm: None,
            },
        );

        let result = service
            .process_check(
                1,
                None,
                MonitorStatus::Down,
                Some("planned restart".to_string()),
            )
            .await
            .unwrap();

        assert!(result.is_none(), "no outage event during maintenance");
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
        let states = service.monitor_states.read().await;
        assert_eq!(states.get(&1).map(|s| s.consecutive_failures), Some(0));
        assert_eq!(
            states.get(&1).map(|s| s.status),
            Some(MonitorStatus::Operational)
        );
        drop(states);
        drop(service);
        let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(log.contains("status_page_maintenances"), "{log}");
        assert!(log.contains("cancelled_at IS NULL"), "{log}");
    }

    /// Even narrower window than `test_process_check_skips_paused_deployment`:
    /// the deployment is still unpaused when `process_check`'s own guard
    /// runs, and only becomes paused afterward — while the in-memory
    /// state-transition logic and lock acquisition run. The
    /// `handle_outage_event` guard is what has to catch this, right before
    /// the incident row would otherwise be inserted.
    #[tokio::test]
    async fn test_handle_outage_event_skips_deployment_paused_after_process_check_guard() {
        let monitor = make_status_monitor_model(1, Some(1));

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![monitor]])
            // process_check's guard: still unpaused.
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            .append_query_results(vec![vec![make_deployment_model(10, "running")]])
            // process_check's maintenance gate: not in a window.
            .append_query_results(vec![vec![maintenance_row(false)]])
            // Nothing was left open for it by an earlier process.
            .append_query_results([Vec::<status_incidents::Model>::new()])
            // process_check resolves the project slug for the outage event
            // metadata before handing off to handle_outage_event.
            .append_query_results(vec![vec![make_project_model(1, "test-project")]])
            // handle_outage_event's guard runs inside a transaction that
            // first takes an advisory lock (an exec, not a query) before
            // re-reading pause state: paused by now.
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            .append_query_results(vec![vec![make_deployment_model(10, "paused")]])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service = OutageDetectionService::new(db, notification_service.clone(), alarm_service);

        // process_check itself still reports the computed transition (the
        // pause hadn't landed yet when it ran) — the guarantee under test is
        // that handle_outage_event, which owns the actual incident row and
        // notification, refuses to act on it once the deployment is paused.
        service
            .process_check(
                1,
                None,
                MonitorStatus::Down,
                Some("Connection refused".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(
            notification_service.send_count(),
            0,
            "no notification when the pause lands right before incident creation"
        );
        assert_eq!(job_queue.send_count(), 0);
    }

    /// Narrower still: the deployment is genuinely unpaused for the whole
    /// locked check-and-insert (so the incident is correctly created), and
    /// only becomes paused in the small gap between the transaction
    /// committing and the notification/alarm/workflow side effects that
    /// follow it — the one window the advisory lock can't cover, since it
    /// only wraps the DB write, not delivery to external systems.
    /// `pause_deployment` resolves the incident as part of ITS locked
    /// transaction (see its comment); this asserts that
    /// `handle_outage_event`'s live re-read of the incident's own status —
    /// not a fresh deployment-pause guess — is what catches that and skips
    /// the now-stale notification.
    #[tokio::test]
    async fn test_handle_outage_event_skips_notification_when_incident_resolved_right_after_creation(
    ) {
        let monitor = make_status_monitor_model(1, Some(1));
        let open_incident = status_incidents::Model {
            id: 42,
            project_id: 1,
            environment_id: Some(1),
            monitor_id: Some(1),
            title: "API Health is down".to_string(),
            public_title: None,
            description: Some("Connection refused".to_string()),
            severity: "critical".to_string(),
            status: "investigating".to_string(),
            started_at: Utc::now(),
            resolved_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let resolved_incident = status_incidents::Model {
            status: "resolved".to_string(),
            resolved_at: Some(Utc::now()),
            ..open_incident.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![monitor]])
            // process_check's guard: still unpaused.
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            .append_query_results(vec![vec![make_deployment_model(10, "running")]])
            // process_check's maintenance gate: not in a window.
            .append_query_results(vec![vec![maintenance_row(false)]])
            // Nothing was left open for it by an earlier process.
            .append_query_results([Vec::<status_incidents::Model>::new()])
            // handle_outage_event's locked guard: still unpaused.
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results(vec![vec![make_environment_model(1, Some(10))]])
            .append_query_results(vec![vec![make_deployment_model(10, "running")]])
            // create_incident_conn's insert.
            .append_query_results(vec![vec![open_incident]])
            // incident_is_open, right before the notification: `pause_deployment`
            // resolved it in the meantime.
            .append_query_results(vec![vec![resolved_incident]])
            .into_connection();

        let db = Arc::new(db);
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let alarm_service = Arc::new(AlarmService::new(
            db.clone(),
            notification_service.clone(),
            job_queue.clone(),
        ));

        let service = OutageDetectionService::new(db, notification_service.clone(), alarm_service);

        service
            .process_check(
                1,
                None,
                MonitorStatus::Down,
                Some("Connection refused".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(
            notification_service.send_count(),
            0,
            "no notification once the incident's own status shows it was resolved"
        );
        assert_eq!(job_queue.send_count(), 0);
    }
}
