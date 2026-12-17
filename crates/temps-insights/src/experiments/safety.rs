// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Safety settings and the safety checker (ADR-126 D7).
//!
//! Every five minutes the checker completes experiments past their planned
//! end, then checks each running experiment. On a breach with the
//! project's automatic stop on, it stops the experiment, makes the flag
//! serve the control everywhere, writes an audit entry and notifies. With
//! automatic stop off it notifies once per experiment. Load: at most
//! [`MAX_PER_TICK`] experiments per tick, each a handful of bounded
//! statements, taken least recently checked first (`safety_checked_at`), so
//! with more running experiments than that every one is still reached in
//! turn. Several servers on one database never check an experiment twice:
//! a tick claims its experiments in one statement (`FOR UPDATE SKIP LOCKED`,
//! stamping `safety_checked_at`), so concurrent ticks take disjoint sets and
//! one checked less than [`RECHECK_AFTER`] ago is left alone. No connection
//! is held across the checks, so a pool of one connection is enough; a stop
//! is claimed on its own row as well.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, QueryFilter, TransactionTrait,
};
use serde::Serialize;
use temps_core::notifications::{
    NotificationData, NotificationPriority, NotificationService, NotificationSource,
    NotificationType,
};
use temps_core::{AuditLogger, AuditOperation};
use temps_entities::{experiment_safety_settings, experiments, projects};
use tracing::{debug, error, info, warn};

use super::results::Thresholds;
use super::service::{EndedBy, ExperimentService, StopIntent};
use super::types::*;
use crate::common::{statement, Binds};
use crate::error::InsightsError;

pub const CHECK_INTERVAL: StdDuration = StdDuration::from_secs(300);
pub const MAX_PER_TICK: u64 = 200;
/// How long after a check an experiment can be claimed again: half the
/// interval, so a tick that runs a little early still reaches it, while a
/// second server ticking at the same time does not.
pub const RECHECK_AFTER: StdDuration = StdDuration::from_secs(150);

/// The automatic stop's audit entry. There is no user: the checker acted.
#[derive(Debug, Clone, Serialize)]
pub struct ExperimentAutoStoppedAudit {
    pub project_id: i32,
    pub experiment_id: i32,
    pub flag_key: String,
    pub reason: String,
    pub environments_replaced: Vec<i32>,
}

impl AuditOperation for ExperimentAutoStoppedAudit {
    fn operation_type(&self) -> String {
        "EXPERIMENT_AUTO_STOPPED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-experiment-safety-checker"
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// The audit entry for an experiment the checker completed at its planned
/// end. There is no user: the checker acted.
#[derive(Debug, Clone, Serialize)]
pub struct ExperimentCompletedAudit {
    pub project_id: i32,
    pub experiment_id: i32,
    pub flag_key: String,
}

impl AuditOperation for ExperimentCompletedAudit {
    fn operation_type(&self) -> String {
        "EXPERIMENT_COMPLETED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-experiment-safety-checker"
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// What one tick did, for logs and tests.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TickOutcome {
    /// Every experiment the tick looked at, in order.
    pub checked: Vec<i32>,
    pub completed: Vec<i32>,
    pub stopped: Vec<i32>,
    pub notified: Vec<i32>,
    /// Stops that had failed part way, finished by this tick.
    pub resumed: Vec<i32>,
}

/// The audit entry for a stop the checker finished after it failed part
/// way. There is no user: the checker acted, on the stop's recorded intent.
#[derive(Debug, Clone, Serialize)]
pub struct ExperimentStopResumedAudit {
    pub project_id: i32,
    pub experiment_id: i32,
    pub flag_key: String,
    pub outcome: &'static str,
    pub reason: Option<String>,
    pub served_control: bool,
    pub environments_replaced: Vec<i32>,
}

impl AuditOperation for ExperimentStopResumedAudit {
    fn operation_type(&self) -> String {
        "EXPERIMENT_STOP_RESUMED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-experiment-safety-checker"
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

fn settings_response(
    project_id: i32,
    row: Option<experiment_safety_settings::Model>,
) -> ExperimentSafetySettings {
    let defaults = Thresholds::default();
    match row {
        Some(row) => ExperimentSafetySettings {
            project_id,
            auto_stop: row.auto_stop,
            max_error_rate_increase: row.max_error_rate_increase,
            max_p95_latency_increase: row.max_p95_latency_increase,
            min_exposed_per_variant: row.min_exposed_per_variant,
            is_default: false,
            updated_at: Some(row.updated_at),
        },
        None => ExperimentSafetySettings {
            project_id,
            auto_stop: defaults.auto_stop,
            max_error_rate_increase: defaults.max_error_rate_increase,
            max_p95_latency_increase: defaults.max_p95_latency_increase,
            min_exposed_per_variant: defaults.min_exposed_per_variant as i32,
            is_default: true,
            updated_at: None,
        },
    }
}

/// Check an update against the column constraints, naming the field.
pub fn validate_settings(
    project_id: i32,
    request: &UpdateExperimentSafetySettingsRequest,
) -> Result<(), InsightsError> {
    if let Some(v) = request.max_error_rate_increase {
        if !(0.0..=1.0).contains(&v) {
            return Err(InsightsError::validation(
                project_id,
                format!("max_error_rate_increase must be 0 to 1; got {v}"),
            ));
        }
    }
    if let Some(v) = request.max_p95_latency_increase {
        if !(v >= 0.0 && v.is_finite()) {
            return Err(InsightsError::validation(
                project_id,
                format!("max_p95_latency_increase must be 0 or more; got {v}"),
            ));
        }
    }
    if let Some(v) = request.min_exposed_per_variant {
        if v < super::results::MIN_EXPOSED_FLOOR {
            return Err(InsightsError::validation(
                project_id,
                format!(
                    "min_exposed_per_variant must be at least {}; got {v}",
                    super::results::MIN_EXPOSED_FLOOR
                ),
            ));
        }
    }
    Ok(())
}

impl ExperimentService {
    pub async fn safety_settings(
        &self,
        project_id: i32,
    ) -> Result<ExperimentSafetySettings, InsightsError> {
        load_settings(self.db.as_ref(), project_id).await
    }

    /// Change the settings, returning them before and after.
    ///
    /// A request changes only the fields it sets. Updates of one project
    /// are serialized (a transaction-scoped advisory lock), so the fields
    /// one leaves alone are read after any concurrent update commits:
    /// otherwise a threshold-only update could write back the `auto_stop`
    /// another request had just turned off.
    pub async fn update_safety_settings(
        &self,
        project_id: i32,
        request: UpdateExperimentSafetySettingsRequest,
        updated_by: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<(ExperimentSafetySettings, ExperimentSafetySettings), InsightsError> {
        validate_settings(project_id, &request)?;
        let save = || InsightsError::db(project_id, "save experiment safety settings");
        let txn = self.db.begin().await.map_err(save())?;
        let mut b = Binds::default();
        let lock = format!(
            "SELECT pg_advisory_xact_lock({}, {})",
            b.push(SETTINGS_LOCK_CLASS),
            b.push(project_id)
        );
        txn.execute(statement(lock, b)).await.map_err(save())?;
        let before = load_settings(&txn, project_id).await?;
        let mut b = Binds::default();
        let sql = format!(
            "INSERT INTO experiment_safety_settings \
                 (project_id, auto_stop, max_error_rate_increase, max_p95_latency_increase, \
                  min_exposed_per_variant, updated_by, updated_at) \
             VALUES ({p}, {auto}, {err}, {lat}, {min}, {by}, {now}) \
             ON CONFLICT (project_id) DO UPDATE SET auto_stop = EXCLUDED.auto_stop, \
                 max_error_rate_increase = EXCLUDED.max_error_rate_increase, \
                 max_p95_latency_increase = EXCLUDED.max_p95_latency_increase, \
                 min_exposed_per_variant = EXCLUDED.min_exposed_per_variant, \
                 updated_by = EXCLUDED.updated_by, updated_at = EXCLUDED.updated_at",
            p = b.push(project_id),
            auto = b.push(request.auto_stop.unwrap_or(before.auto_stop)),
            err = b.push(
                request
                    .max_error_rate_increase
                    .unwrap_or(before.max_error_rate_increase)
            ),
            lat = b.push(
                request
                    .max_p95_latency_increase
                    .unwrap_or(before.max_p95_latency_increase)
            ),
            min = b.push(
                request
                    .min_exposed_per_variant
                    .unwrap_or(before.min_exposed_per_variant)
            ),
            by = b.push(updated_by),
            now = b.push(now),
        );
        txn.execute(statement(sql, b)).await.map_err(save())?;
        let after = load_settings(&txn, project_id).await?;
        txn.commit().await.map_err(save())?;
        Ok((before, after))
    }
}

/// The first key of the advisory lock that serializes one project's
/// safety-setting updates; the second is the project ID.
pub(crate) const SETTINGS_LOCK_CLASS: i32 = 0x05af_e5e7;

async fn load_settings<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
) -> Result<ExperimentSafetySettings, InsightsError> {
    let project = projects::Entity::find_by_id(project_id)
        .one(db)
        .await
        .map_err(InsightsError::db(project_id, "load project"))?;
    if project.is_none() {
        return Err(InsightsError::ProjectNotFound { project_id });
    }
    let row = experiment_safety_settings::Entity::find_by_id(project_id)
        .one(db)
        .await
        .map_err(InsightsError::db(
            project_id,
            "load experiment safety settings",
        ))?;
    Ok(settings_response(project_id, row))
}

pub struct SafetyChecker {
    service: Arc<ExperimentService>,
    notifications: Arc<dyn NotificationService>,
    audit: Arc<dyn AuditLogger>,
    per_tick: u64,
}

#[derive(Debug, FromQueryResult)]
struct ClaimedRow {
    id: i32,
}

impl SafetyChecker {
    pub fn new(
        service: Arc<ExperimentService>,
        notifications: Arc<dyn NotificationService>,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        Self {
            service,
            notifications,
            audit,
            per_tick: MAX_PER_TICK,
        }
    }

    /// Check at most `per_tick` experiments per tick (tests use a small
    /// number to see the rotation).
    pub fn with_per_tick(mut self, per_tick: u64) -> Self {
        self.per_tick = per_tick.max(1);
        self
    }

    /// Send a safety notification; whether it went out.
    async fn notify(
        &self,
        project_id: i32,
        title: String,
        message: String,
        metadata: HashMap<String, String>,
    ) -> bool {
        let notification = NotificationData {
            id: format!("experiment-safety-{}", Utc::now().timestamp_millis()),
            title,
            message,
            notification_type: NotificationType::Warning,
            priority: NotificationPriority::High,
            severity: Some("warning".into()),
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: false,
            project_id: Some(project_id),
            environment_id: None,
            source: Some(NotificationSource::MetricAlert),
            extra_sources: Vec::new(),
        };
        match self
            .notifications
            .send_notification_confirmed(notification)
            .await
        {
            Ok(true) => true,
            Ok(false) => {
                warn!("An experiment safety notification reached no destination");
                false
            }
            Err(e) => {
                warn!(error = %e, "Failed to send an experiment safety notification");
                false
            }
        }
    }

    /// One pass over the running experiments this process claims.
    pub async fn tick(&self, now: DateTime<Utc>) -> Result<TickOutcome, InsightsError> {
        // Every process refreshes what its ingest records: an experiment
        // started or stopped through another server reaches this one's
        // exposure recorder here.
        self.service.refresh_running().await;
        self.check_running(now).await
    }

    /// Claim up to `per_tick` running experiments, least recently checked
    /// first, and mark them checked now, in one statement. Rows another tick
    /// holds are skipped and recently checked ones wait, so concurrent ticks
    /// take disjoint sets. Marked first, so an experiment whose check keeps
    /// failing still goes to the back of the queue.
    async fn claim_running(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<experiments::Model>, InsightsError> {
        let recheck = chrono::Duration::from_std(RECHECK_AFTER)
            .unwrap_or_else(|_| chrono::Duration::seconds(150));
        let mut b = Binds::default();
        let sql = format!(
            "WITH picked AS ( \
                 SELECT id, safety_checked_at AS previous FROM experiments \
                 WHERE status = 'running' \
                   AND (safety_checked_at IS NULL OR safety_checked_at <= {due}) \
                 ORDER BY safety_checked_at IS NOT NULL, safety_checked_at, id \
                 LIMIT {limit} FOR UPDATE SKIP LOCKED \
             ), claimed AS ( \
                 UPDATE experiments e SET safety_checked_at = {now} \
                 FROM picked WHERE e.id = picked.id \
                 RETURNING e.id, picked.previous \
             ) \
             SELECT id FROM claimed ORDER BY previous IS NOT NULL, previous, id",
            due = b.push(now - recheck),
            limit = b.push(i64::try_from(self.per_tick).unwrap_or(i64::MAX)),
            now = b.push(now),
        );
        let db = self.service.db.clone();
        let order: Vec<i32> = ClaimedRow::find_by_statement(statement(sql, b))
            .all(db.as_ref())
            .await
            .map_err(InsightsError::db(0, "claim running experiments to check"))?
            .into_iter()
            .map(|r| r.id)
            .collect();
        if order.is_empty() {
            return Ok(Vec::new());
        }
        let mut models = experiments::Entity::find()
            .filter(experiments::Column::Id.is_in(order.clone()))
            .all(db.as_ref())
            .await
            .map_err(InsightsError::db(0, "load the claimed experiments"))?;
        models.sort_by_key(|m| order.iter().position(|id| *id == m.id));
        Ok(models)
    }

    async fn check_running(&self, now: DateTime<Utc>) -> Result<TickOutcome, InsightsError> {
        let mut outcome = TickOutcome::default();
        // A failure to list them does not keep the running ones unchecked.
        if let Err(e) = self.resume_stalled_stops(now, &mut outcome).await {
            error!(error = %e, "Failed to resume stalled experiment stops");
        }
        for model in self.claim_running(now).await? {
            let (project_id, experiment_id) = (model.project_id, model.id);
            outcome.checked.push(experiment_id);
            if model.ends_at.is_some_and(|end| end <= now) {
                match self
                    .service
                    .end(
                        project_id,
                        experiment_id,
                        StopIntent {
                            outcome: ExperimentStatus::Completed,
                            reason: None,
                            serve_control: false,
                            by: Some(EndedBy::PlannedEnd),
                        },
                        now,
                    )
                    .await
                {
                    Ok(ended) => {
                        outcome.completed.push(experiment_id);
                        let audit = ExperimentCompletedAudit {
                            project_id,
                            experiment_id,
                            flag_key: ended.flag_key,
                        };
                        if let Err(e) = self.audit.create_audit_log(&audit).await {
                            warn!(project_id, experiment_id, error = %e, "Failed to audit a planned experiment completion");
                        }
                    }
                    Err(e) => {
                        error!(project_id, experiment_id, error = %e, "Failed to complete experiment")
                    }
                }
                continue;
            }
            if let Err(e) = self.check_one(&model, now, &mut outcome).await {
                error!(project_id, experiment_id, error = %e, "Experiment safety check failed");
            }
        }
        Ok(outcome)
    }

    /// Finish the stops that failed part way (a flag write that failed, a
    /// process that died) and are no longer claimed, as each set out to:
    /// otherwise an environment could keep serving a variant the stop was
    /// switching off, with nothing retrying it.
    async fn resume_stalled_stops(
        &self,
        now: DateTime<Utc>,
        outcome: &mut TickOutcome,
    ) -> Result<(), InsightsError> {
        for model in self.service.stalled_stops(now, self.per_tick).await? {
            let (project_id, experiment_id) = (model.project_id, model.id);
            let ended_as = model
                .stop_outcome
                .as_deref()
                .and_then(ExperimentStatus::parse)
                .unwrap_or(ExperimentStatus::Stopped);
            let stopped = match self
                .service
                .end(
                    project_id,
                    experiment_id,
                    StopIntent {
                        outcome: ended_as,
                        reason: model.stop_reason.clone(),
                        serve_control: model.stop_serve_control,
                        by: None,
                    },
                    now,
                )
                .await
            {
                Ok(stopped) => stopped,
                // Another server resumed it first.
                Err(InsightsError::Conflict { .. }) => {
                    debug!(
                        project_id,
                        experiment_id, "A stalled experiment stop was resumed elsewhere"
                    );
                    continue;
                }
                Err(e) => {
                    error!(project_id, experiment_id, error = %e, "Failed to resume a stalled experiment stop");
                    continue;
                }
            };
            let audit = ExperimentStopResumedAudit {
                project_id,
                experiment_id,
                flag_key: stopped.flag_key.clone(),
                outcome: ended_as.as_str(),
                reason: model.stop_reason.clone(),
                served_control: model.stop_serve_control,
                environments_replaced: stopped
                    .replaced_rules
                    .iter()
                    .flatten()
                    .map(|r| r.environment_id)
                    .collect(),
            };
            if let Err(e) = self.audit.create_audit_log(&audit).await {
                warn!(project_id, experiment_id, error = %e, "Failed to audit a resumed experiment stop");
            }
            let served = if model.stop_serve_control {
                format!(
                    " Flag '{}' now serves '{}' in every environment; the replaced rules are kept on the experiment.",
                    stopped.flag_key, stopped.control_variant
                )
            } else {
                String::new()
            };
            self.notify(
                project_id,
                format!("Experiment '{}' finished stopping", stopped.name),
                format!(
                    "An earlier stop failed part way and was retried: {}.{served}",
                    model
                        .stop_reason
                        .as_deref()
                        .unwrap_or("planned end reached")
                ),
                HashMap::from([
                    ("project_id".to_string(), project_id.to_string()),
                    ("experiment_id".to_string(), experiment_id.to_string()),
                    ("action".to_string(), "stop_resumed".to_string()),
                ]),
            )
            .await;
            info!(
                project_id,
                experiment_id,
                outcome = ended_as.as_str(),
                "Resumed an experiment stop that had failed part way"
            );
            outcome.resumed.push(experiment_id);
        }
        Ok(())
    }

    /// Record that a breach is being notified, unless another server already
    /// did: a check whose batch ran past its claim can overlap the next
    /// server's check of the same experiment, and both read the warning as
    /// unsent. The conditional write lets one of them send it.
    async fn claim_breach_notice(
        &self,
        model: &experiments::Model,
        now: DateTime<Utc>,
    ) -> Result<bool, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments SET breach_notified_at = {now} \
             WHERE id = {id} AND project_id = {p} AND status = 'running' \
               AND breach_notified_at IS NULL",
            now = b.push(now),
            id = b.push(model.id),
            p = b.push(model.project_id),
        );
        let result =
            self.service
                .db
                .execute(statement(sql, b))
                .await
                .map_err(InsightsError::db(
                    model.project_id,
                    format!("mark experiment {} notified", model.id),
                ))?;
        Ok(result.rows_affected() == 1)
    }

    /// Give back the claim taken at `now` after its warning failed to send,
    /// so a later check sends it.
    async fn release_breach_notice(
        &self,
        model: &experiments::Model,
        now: DateTime<Utc>,
    ) -> Result<(), InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments SET breach_notified_at = NULL \
             WHERE id = {id} AND project_id = {p} AND breach_notified_at = {now}",
            id = b.push(model.id),
            p = b.push(model.project_id),
            now = b.push(now),
        );
        self.service
            .db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                model.project_id,
                format!("clear the notified mark of experiment {}", model.id),
            ))?;
        Ok(())
    }

    pub(super) async fn check_one(
        &self,
        model: &experiments::Model,
        now: DateTime<Utc>,
        outcome: &mut TickOutcome,
    ) -> Result<(), InsightsError> {
        let (project_id, experiment_id) = (model.project_id, model.id);
        let thresholds = self.service.thresholds(project_id).await?;
        let exposed = self
            .service
            .exposed_by_variant(project_id, model, now)
            .await?;
        let (checks, _) = self
            .service
            .safety(project_id, model, &exposed, &thresholds, now)
            .await?;
        let breaches: Vec<&SafetyCheck> = checks.iter().filter(|c| c.breached).collect();
        if breaches.is_empty() {
            return Ok(());
        }
        let summary = breaches
            .iter()
            .map(|c| format!("{} on '{}': {}", c.check, c.variant, c.detail))
            .collect::<Vec<_>>()
            .join("; ");
        let mut metadata = HashMap::from([
            ("project_id".to_string(), project_id.to_string()),
            ("experiment_id".to_string(), experiment_id.to_string()),
        ]);
        if thresholds.auto_stop {
            let reason = format!("Automatic stop: {summary}");
            let stopped = self
                .service
                .end(
                    project_id,
                    experiment_id,
                    StopIntent {
                        outcome: ExperimentStatus::Stopped,
                        reason: Some(reason.clone()),
                        serve_control: true,
                        by: Some(EndedBy::SafetyCheck),
                    },
                    now,
                )
                .await?;
            let audit = ExperimentAutoStoppedAudit {
                project_id,
                experiment_id,
                flag_key: stopped.flag_key.clone(),
                reason: reason.clone(),
                environments_replaced: stopped
                    .replaced_rules
                    .iter()
                    .flatten()
                    .map(|r| r.environment_id)
                    .collect(),
            };
            if let Err(e) = self.audit.create_audit_log(&audit).await {
                warn!(project_id, experiment_id, error = %e, "Failed to audit an automatic experiment stop");
            }
            metadata.insert("action".into(), "stopped".into());
            self.notify(
                project_id,
                format!("Experiment '{}' stopped automatically", stopped.name),
                format!(
                    "{reason}. Flag '{}' now serves '{}' in every environment; the replaced rules are kept on the experiment.",
                    stopped.flag_key, stopped.control_variant
                ),
                metadata,
            )
            .await;
            info!(
                project_id,
                experiment_id, "Experiment stopped automatically on a safety breach"
            );
            outcome.stopped.push(experiment_id);
        } else if model.breach_notified_at.is_none() && self.claim_breach_notice(model, now).await?
        {
            metadata.insert("action".into(), "notified".into());
            let sent = self
                .notify(
                    project_id,
                    format!("Experiment '{}' failed a safety check", model.name),
                    format!(
                        "{summary}. Automatic stop is off for this project, so the experiment keeps running."
                    ),
                    metadata,
                )
                .await;
            if sent {
                outcome.notified.push(experiment_id);
            } else {
                self.release_breach_notice(model, now).await?;
            }
        }
        Ok(())
    }
}

/// Run the checker every [`CHECK_INTERVAL`] until the process exits.
pub fn spawn_safety_checker(checker: Arc<SafetyChecker>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match checker.tick(Utc::now()).await {
                Ok(outcome)
                    if !(outcome.completed.is_empty()
                        && outcome.stopped.is_empty()
                        && outcome.notified.is_empty()) =>
                {
                    info!(?outcome, "Experiment safety check acted")
                }
                Ok(_) => {}
                Err(e) => error!(error = %e, "Experiment safety check failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_out_of_range_are_refused_with_the_field() {
        let refused = |request: UpdateExperimentSafetySettingsRequest| {
            validate_settings(4, &request).unwrap_err().to_string()
        };
        assert!(refused(UpdateExperimentSafetySettingsRequest {
            max_error_rate_increase: Some(1.5),
            ..Default::default()
        })
        .contains("max_error_rate_increase"));
        assert!(refused(UpdateExperimentSafetySettingsRequest {
            max_p95_latency_increase: Some(-0.1),
            ..Default::default()
        })
        .contains("max_p95_latency_increase"));
        assert!(refused(UpdateExperimentSafetySettingsRequest {
            min_exposed_per_variant: Some(5),
            ..Default::default()
        })
        .contains("min_exposed_per_variant"));
        // The documented lowest is the enforced one.
        assert!(refused(UpdateExperimentSafetySettingsRequest {
            min_exposed_per_variant: Some(99),
            ..Default::default()
        })
        .contains("at least 100"));
        validate_settings(
            4,
            &UpdateExperimentSafetySettingsRequest {
                min_exposed_per_variant: Some(100),
                ..Default::default()
            },
        )
        .unwrap();
        validate_settings(4, &UpdateExperimentSafetySettingsRequest::default()).unwrap();
    }

    #[test]
    fn defaults_match_the_column_defaults() {
        let settings = settings_response(3, None);
        assert!(settings.is_default && !settings.auto_stop);
        assert_eq!(settings.max_error_rate_increase, 0.02);
        assert_eq!(settings.max_p95_latency_increase, 0.25);
        assert_eq!(settings.min_exposed_per_variant, 100);
    }
}
