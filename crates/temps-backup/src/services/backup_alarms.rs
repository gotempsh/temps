// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Closing backup-failed alarms once their condition ends.
//!
//! [`close_recovered_backup_alarms`] runs on the 5-minute backup alert tick and
//! judges every open alarm against the `backups` table as it is, rather than
//! reacting to a completion event: whichever path completed the backup, and
//! whatever restarted between its completion and the alarm, the next tick
//! finds the completed row.
//!
//! An alarm closes when:
//!
//! - a backup of the same thing **started after** the failed one and completed.
//!   Start times decide, so an older run finishing late closes nothing newer;
//! - or nothing is left that could ever complete: its schedule, its service, or
//!   the S3 source of an ad-hoc run was deleted.
//!
//! "The same thing" is the control plane or one service, plus:
//!
//! - for a scheduled run, the schedule. Not its S3 source: pointing a schedule
//!   at another bucket is how a failing one gets repaired;
//! - for an ad-hoc run, the S3 source. Any run to it counts, scheduled ones
//!   included, as nobody may ever repeat the ad-hoc one.
//!
//! A service is matched without its engine, which changes when the service moves
//! node or image while the question stays "is this service backed up?".
//!
//! Alarms record their scope ([`BackupScope::record_in`]). Those raised before
//! that name only their `backup_id`, whose row tells the rest.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::{
    sea_query::Expr, ColumnTrait, Condition, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, JoinType, QueryFilter, QuerySelect, RelationTrait,
};
use temps_alarms::alarm_service::{AlarmError, AlarmService, AlarmType};
use temps_entities::{
    alarms, backup_schedules, backups, external_service_backups, external_services, s3_sources,
};
use thiserror::Error;

/// Rows of `backups` that hold the control plane itself. Like the run listing,
/// a row without an engine counts as one; unlike it, not when it names a
/// service. Matched as text: `metadata` is a text column, and casting it would
/// let one malformed row fail the whole sweep.
const CONTROL_PLANE_BACKUP: &str = r#"(
    "backups"."metadata" ~ '"engine"[[:space:]]*:[[:space:]]*"control_plane"'
    OR ("backups"."metadata" !~ '"engine"[[:space:]]*:'
        AND "backups"."metadata" NOT LIKE '%service_id"%')
)"#;

#[derive(Debug, Error)]
pub enum BackupAlarmError {
    #[error("Could not {operation} for the open backup alarms: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    #[error("Could not {operation}: {source}")]
    Alarm {
        operation: &'static str,
        #[source]
        source: AlarmError,
    },
}

fn database_error(operation: &'static str) -> impl FnOnce(DbErr) -> BackupAlarmError {
    move |source| BackupAlarmError::Database { operation, source }
}

/// What a backup holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BackupTarget {
    ControlPlane,
    Service(i32),
}

impl BackupTarget {
    fn of_service(service_id: Option<i32>) -> Self {
        service_id.map_or(Self::ControlPlane, Self::Service)
    }
}

/// What a backup run was for, and when it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BackupScope {
    pub target: BackupTarget,
    /// `None` for an ad-hoc run.
    pub schedule_id: Option<i32>,
    pub s3_source_id: i32,
    pub started_at: DateTime<Utc>,
}

fn id_at(value: &serde_json::Value, key: &str) -> Option<i32> {
    i32::try_from(value.get(key)?.as_i64()?).ok()
}

impl BackupScope {
    /// The scope of a `backups` row whose child row, if any, is for
    /// `child_service_id`. `None` when the row does not tell what it holds.
    pub(crate) fn of(backup: &backups::Model, child_service_id: Option<i32>) -> Option<Self> {
        let metadata: serde_json::Value =
            serde_json::from_str(&backup.metadata).unwrap_or_default();
        let service_id = child_service_id.or_else(|| id_at(&metadata, "service_id"));
        let target = match (service_id, metadata.get("engine").and_then(|e| e.as_str())) {
            (Some(service_id), _) => BackupTarget::Service(service_id),
            (None, Some("control_plane")) => BackupTarget::ControlPlane,
            (None, _) => return None,
        };
        Some(Self {
            target,
            schedule_id: backup.schedule_id,
            s3_source_id: backup.s3_source_id,
            started_at: backup.started_at,
        })
    }

    /// Write the scope into an alarm's `metadata`.
    pub(crate) fn record_in(&self, metadata: &mut serde_json::Value) {
        let service_id = match self.target {
            BackupTarget::ControlPlane => None,
            BackupTarget::Service(service_id) => Some(service_id),
        };
        metadata["service_id"] = service_id.into();
        metadata["schedule_id"] = self.schedule_id.into();
        metadata["s3_source_id"] = self.s3_source_id.into();
        metadata["backup_started_at"] = self.started_at.to_rfc3339().into();
    }

    /// The scope [`Self::record_in`] wrote, if it did.
    fn recorded_in(metadata: &serde_json::Value) -> Option<Self> {
        let started_at = metadata.get("backup_started_at")?.as_str()?;
        Some(Self {
            target: BackupTarget::of_service(id_at(metadata, "service_id")),
            schedule_id: id_at(metadata, "schedule_id"),
            s3_source_id: id_at(metadata, "s3_source_id")?,
            started_at: DateTime::parse_from_rfc3339(started_at)
                .ok()?
                .with_timezone(&Utc),
        })
    }
}

/// What is known about the failure an alarm was raised for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Of(BackupScope),
    /// Its backup row was deleted and the alarm, raised before scopes were
    /// recorded, says nothing more. Nothing can ever be matched to it, and a
    /// failure that persists raises an alarm of its own.
    BackupDeleted,
    /// Not told by the alarm or its backup: left to the operator.
    Unknown,
}

/// The service of each of `backup_ids` that has a child row.
pub(crate) async fn children_services(
    db: &DatabaseConnection,
    backup_ids: Vec<i32>,
) -> Result<HashMap<i32, i32>, DbErr> {
    let children = external_service_backups::Entity::find()
        .filter(external_service_backups::Column::BackupId.is_in(backup_ids))
        .all(db)
        .await?;
    Ok(children
        .into_iter()
        .map(|child| (child.backup_id, child.service_id))
        .collect())
}

fn alarm_backup_id(alarm: &alarms::Model) -> Option<i32> {
    id_at(alarm.metadata.as_ref()?, "backup_id")
}

fn failure_of(
    alarm: &alarms::Model,
    backups: &HashMap<i32, backups::Model>,
    services: &HashMap<i32, i32>,
) -> Failure {
    let recorded = alarm.metadata.as_ref().and_then(BackupScope::recorded_in);
    let Some(backup_id) = alarm_backup_id(alarm) else {
        return recorded.map_or(Failure::Unknown, Failure::Of);
    };
    match (backups.get(&backup_id), recorded) {
        (_, Some(scope)) => Failure::Of(scope),
        (Some(backup), None) => BackupScope::of(backup, services.get(&backup_id).copied())
            .map_or(Failure::Unknown, Failure::Of),
        (None, None) => Failure::BackupDeleted,
    }
}

/// The newest completed backup of one schedule, S3 source and target.
#[derive(Debug, FromQueryResult)]
struct LatestSuccess {
    schedule_id: Option<i32>,
    s3_source_id: i32,
    service_id: Option<i32>,
    started_at: DateTime<Utc>,
}

/// What exists and what succeeded, for the failures under judgement.
#[derive(Debug, Default)]
struct Recoveries {
    schedules: HashSet<i32>,
    services: HashSet<i32>,
    s3_sources: HashSet<i32>,
    by_schedule: HashMap<(i32, BackupTarget), DateTime<Utc>>,
    by_source: HashMap<(i32, BackupTarget), DateTime<Utc>>,
}

impl Recoveries {
    fn add(&mut self, success: LatestSuccess) {
        let target = BackupTarget::of_service(success.service_id);
        let keep_newest = |newest: &mut DateTime<Utc>| {
            *newest = (*newest).max(success.started_at);
        };
        keep_newest(
            self.by_source
                .entry((success.s3_source_id, target))
                .or_insert(success.started_at),
        );
        if let Some(schedule_id) = success.schedule_id {
            keep_newest(
                self.by_schedule
                    .entry((schedule_id, target))
                    .or_insert(success.started_at),
            );
        }
    }

    /// Whether the condition behind `failure` is over.
    fn ended(&self, failure: &BackupScope) -> bool {
        if let BackupTarget::Service(service_id) = failure.target {
            if !self.services.contains(&service_id) {
                return true;
            }
        }
        let newest = match failure.schedule_id {
            Some(schedule_id) => {
                if !self.schedules.contains(&schedule_id) {
                    return true;
                }
                self.by_schedule.get(&(schedule_id, failure.target))
            }
            None => {
                if !self.s3_sources.contains(&failure.s3_source_id) {
                    return true;
                }
                self.by_source.get(&(failure.s3_source_id, failure.target))
            }
        };
        newest.is_some_and(|started_at| *started_at > failure.started_at)
    }
}

/// Read what decides whether `failures` are over, in a fixed number of queries.
async fn recoveries(
    db: &DatabaseConnection,
    failures: &[BackupScope],
) -> Result<Recoveries, BackupAlarmError> {
    let mut recoveries = Recoveries::default();
    let Some(oldest) = failures.iter().map(|failure| failure.started_at).min() else {
        return Ok(recoveries);
    };
    let schedules: HashSet<i32> = failures.iter().filter_map(|f| f.schedule_id).collect();
    let services: HashSet<i32> = failures
        .iter()
        .filter_map(|failure| match failure.target {
            BackupTarget::Service(service_id) => Some(service_id),
            BackupTarget::ControlPlane => None,
        })
        .collect();
    let s3_sources: HashSet<i32> = failures
        .iter()
        .filter(|failure| failure.schedule_id.is_none())
        .map(|failure| failure.s3_source_id)
        .collect();

    recoveries.schedules = backup_schedules::Entity::find()
        .select_only()
        .column(backup_schedules::Column::Id)
        .filter(backup_schedules::Column::Id.is_in(schedules.iter().copied()))
        .into_tuple::<i32>()
        .all(db)
        .await
        .map_err(database_error("read the schedules"))?
        .into_iter()
        .collect();
    recoveries.services = external_services::Entity::find()
        .select_only()
        .column(external_services::Column::Id)
        .filter(external_services::Column::Id.is_in(services))
        .into_tuple::<i32>()
        .all(db)
        .await
        .map_err(database_error("read the services"))?
        .into_iter()
        .collect();
    recoveries.s3_sources = s3_sources::Entity::find()
        .select_only()
        .column(s3_sources::Column::Id)
        .filter(s3_sources::Column::Id.is_in(s3_sources.iter().copied()))
        .into_tuple::<i32>()
        .all(db)
        .await
        .map_err(database_error("read the S3 sources"))?
        .into_iter()
        .collect();

    let successes = backups::Entity::find()
        .select_only()
        .column(backups::Column::ScheduleId)
        .column(backups::Column::S3SourceId)
        .column(external_service_backups::Column::ServiceId)
        .column_as(backups::Column::StartedAt.max(), "started_at")
        .join(
            JoinType::LeftJoin,
            backups::Relation::ExternalServiceBackups.def(),
        )
        .filter(backups::Column::State.eq("completed"))
        .filter(backups::Column::StartedAt.gt(oldest))
        .filter(
            Condition::any()
                .add(backups::Column::ScheduleId.is_in(schedules))
                .add(backups::Column::S3SourceId.is_in(s3_sources)),
        )
        .filter(
            Condition::any()
                .add(external_service_backups::Column::ServiceId.is_not_null())
                .add(Expr::cust(CONTROL_PLANE_BACKUP)),
        )
        .group_by(backups::Column::ScheduleId)
        .group_by(backups::Column::S3SourceId)
        .group_by(external_service_backups::Column::ServiceId)
        .into_model::<LatestSuccess>()
        .all(db)
        .await
        .map_err(database_error("read the completed backups"))?;
    for success in successes {
        recoveries.add(success);
    }
    Ok(recoveries)
}

/// Close the open backup-failed alarms whose condition is over (see the module
/// documentation), returning their ids. Safe to repeat: a failed pass closes
/// nothing it should not and the next one starts from the rows again.
pub async fn close_recovered_backup_alarms(
    db: &DatabaseConnection,
    alarm_service: &AlarmService,
) -> Result<Vec<i32>, BackupAlarmError> {
    let open = alarm_service
        .open_system_alarms(AlarmType::BackupFailed)
        .await
        .map_err(|source| BackupAlarmError::Alarm {
            operation: "read the open backup alarms",
            source,
        })?;
    let backup_ids: Vec<i32> = open.iter().filter_map(alarm_backup_id).collect();
    if open.is_empty() {
        return Ok(Vec::new());
    }

    let backups: HashMap<i32, backups::Model> = backups::Entity::find()
        .filter(backups::Column::Id.is_in(backup_ids.iter().copied()))
        .all(db)
        .await
        .map_err(database_error("read the failed backups"))?
        .into_iter()
        .map(|backup| (backup.id, backup))
        .collect();
    let services = children_services(db, backup_ids)
        .await
        .map_err(database_error("read the services of the failed backups"))?;

    let failures: Vec<(alarms::Model, Failure)> = open
        .into_iter()
        .map(|alarm| {
            let failure = failure_of(&alarm, &backups, &services);
            (alarm, failure)
        })
        .collect();
    let scopes: Vec<BackupScope> = failures
        .iter()
        .filter_map(|(_, failure)| match failure {
            Failure::Of(scope) => Some(*scope),
            Failure::BackupDeleted | Failure::Unknown => None,
        })
        .collect();
    let recoveries = recoveries(db, &scopes).await?;

    let ended: Vec<alarms::Model> = failures
        .into_iter()
        .filter(|(_, failure)| match failure {
            Failure::Of(scope) => recoveries.ended(scope),
            Failure::BackupDeleted => true,
            Failure::Unknown => false,
        })
        .map(|(alarm, _)| alarm)
        .collect();
    alarm_service
        .resolve_open_alarms(ended, AlarmType::BackupFailed)
        .await
        .map_err(|source| BackupAlarmError::Alarm {
            operation: "close the recovered backup alarms",
            source,
        })
}

#[cfg(test)]
mod tests;
