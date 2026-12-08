// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Closing backup-failed alarms once their condition ends.
//!
//! [`close_recovered_backup_alarms`] runs every few minutes, in a task of its
//! own, and judges every open alarm against the `backups` table as it is, rather than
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
//! A row nobody can read (its `metadata` is not a JSON object, or names an
//! invalid service) is never taken for a success.
//!
//! A service is matched without its engine, which changes when the service moves
//! node or image while the question stays "is this service backed up?".
//!
//! Alarms record their scope ([`BackupScope::record_in`]). Those raised before
//! that name only their `backup_id`, whose row tells the rest.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QuerySelect, Statement, Value as DbValue,
};
use serde_json::Value as JsonValue;
use temps_alarms::alarm_service::{AlarmError, AlarmService, AlarmType};
use temps_entities::{
    alarms, backup_schedules, backups, external_service_backups, external_services, s3_sources,
};
use thiserror::Error;

/// Most alarms one pass closes. Each sends a notification, so a backlog (the
/// first pass after an upgrade) is worked off over several.
const MAX_CLOSED_PER_PASS: usize = 20;

/// Most ids or lookups put into one statement, to stay far below the number of
/// bind parameters PostgreSQL accepts.
const BATCH: usize = 500;

/// Completed backups read at once per thing that failed, newest first. The
/// newest one that counts decides; older ones are read only while none does.
const CANDIDATES_PER_LOOKUP: usize = 20;

/// Key in a backup's `metadata` naming the schedule whose run it belongs to,
/// for a row whose `schedule_id` is empty. Filling that column instead would
/// put the row under the schedule's retention, which deletes backups.
pub(crate) const ON_BEHALF_OF_SCHEDULE: &str = "on_behalf_of_schedule_id";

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

    fn service_id(self) -> Option<i32> {
        match self {
            Self::ControlPlane => None,
            Self::Service(service_id) => Some(service_id),
        }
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

/// The id at `key`: `None` when it is missing or no id, `Some(None)` when it
/// is an explicit `null`.
fn optional_id(value: &JsonValue, key: &str) -> Option<Option<i32>> {
    match value.get(key)? {
        JsonValue::Null => Some(None),
        id => i32::try_from(id.as_i64()?).ok().map(Some),
    }
}

/// What a `backups` row without a child row holds, as its `metadata` tells.
fn target_named_in(metadata: &JsonValue) -> Option<BackupTarget> {
    if !metadata.is_object() {
        return None;
    }
    if metadata.get("service_id").is_some() {
        if let Some(service_id) = optional_id(metadata, "service_id")? {
            return Some(BackupTarget::Service(service_id));
        }
    }
    match metadata.get("engine") {
        // Control-plane rows did not always name their engine.
        None => Some(BackupTarget::ControlPlane),
        Some(engine) => (engine == "control_plane").then_some(BackupTarget::ControlPlane),
    }
}

impl BackupScope {
    /// The scope of a `backups` row whose child row, if any, is for
    /// `child_service_id`. `None` when the row does not tell what it holds.
    pub(crate) fn of(backup: &backups::Model, child_service_id: Option<i32>) -> Option<Self> {
        Self::of_row(
            &backup.metadata,
            backup.schedule_id,
            backup.s3_source_id,
            backup.started_at,
            child_service_id,
        )
    }

    fn of_row(
        metadata: &str,
        schedule_id: Option<i32>,
        s3_source_id: i32,
        started_at: DateTime<Utc>,
        child_service_id: Option<i32>,
    ) -> Option<Self> {
        let metadata: JsonValue = serde_json::from_str(metadata).unwrap_or_default();
        Some(Self {
            target: match child_service_id {
                Some(service_id) => BackupTarget::Service(service_id),
                None => target_named_in(&metadata)?,
            },
            schedule_id: schedule_id
                .or_else(|| optional_id(&metadata, ON_BEHALF_OF_SCHEDULE).flatten()),
            s3_source_id,
            started_at,
        })
    }

    /// Write the scope into an alarm's `metadata`.
    pub(crate) fn record_in(&self, metadata: &mut JsonValue) {
        metadata["service_id"] = self.target.service_id().into();
        metadata["schedule_id"] = self.schedule_id.into();
        metadata["s3_source_id"] = self.s3_source_id.into();
        metadata["backup_started_at"] = self.started_at.to_rfc3339().into();
    }

    /// The scope [`Self::record_in`] wrote. `None` when it did not, or when any
    /// part of it is missing or unreadable: half a scope would be a wider one.
    fn recorded_in(metadata: &JsonValue) -> Option<Self> {
        let started_at = metadata.get("backup_started_at")?.as_str()?;
        Some(Self {
            target: BackupTarget::of_service(optional_id(metadata, "service_id")?),
            schedule_id: optional_id(metadata, "schedule_id")?,
            s3_source_id: optional_id(metadata, "s3_source_id")??,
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
    backup_ids: &[i32],
) -> Result<HashMap<i32, i32>, DbErr> {
    let mut services = HashMap::new();
    for batch in backup_ids.chunks(BATCH) {
        let children = external_service_backups::Entity::find()
            .filter(external_service_backups::Column::BackupId.is_in(batch.iter().copied()))
            .all(db)
            .await?;
        services.extend(
            children
                .into_iter()
                .map(|child| (child.backup_id, child.service_id)),
        );
    }
    Ok(services)
}

fn alarm_backup_id(alarm: &alarms::Model) -> Option<i32> {
    optional_id(alarm.metadata.as_ref()?, "backup_id")?
}

fn failure_of(
    alarm: &alarms::Model,
    backups: &HashMap<i32, backups::Model>,
    services: &HashMap<i32, i32>,
) -> Failure {
    let recorded = alarm.metadata.as_ref().and_then(BackupScope::recorded_in);
    let was_recorded = alarm
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.get("backup_started_at").is_some());
    let Some(backup_id) = alarm_backup_id(alarm) else {
        return recorded.map_or(Failure::Unknown, Failure::Of);
    };
    match (backups.get(&backup_id), recorded) {
        (_, Some(scope)) => Failure::Of(scope),
        (Some(backup), None) => BackupScope::of(backup, services.get(&backup_id).copied())
            .map_or(Failure::Unknown, Failure::Of),
        // It says more, only not readably.
        (None, None) if was_recorded => Failure::Unknown,
        (None, None) => Failure::BackupDeleted,
    }
}

/// What a success must match to end a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Origin {
    Schedule(i32),
    S3Source(i32),
}

/// The thing that failed. Open alarms about the same one share a lookup.
type Subject = (Origin, BackupTarget);

impl BackupScope {
    fn origin(&self) -> Origin {
        match self.schedule_id {
            Some(schedule_id) => Origin::Schedule(schedule_id),
            None => Origin::S3Source(self.s3_source_id),
        }
    }

    fn subject(&self) -> Subject {
        (self.origin(), self.target)
    }

    /// Whether this run, had it completed, is one of `subject`.
    fn is_of(&self, (origin, target): Subject) -> bool {
        self.target == target
            && match origin {
                Origin::Schedule(schedule_id) => self.schedule_id == Some(schedule_id),
                Origin::S3Source(s3_source_id) => self.s3_source_id == s3_source_id,
            }
    }
}

/// A completed backup that may be one of the subject it was looked up for.
#[derive(Debug, FromQueryResult)]
struct Candidate {
    lookup: i32,
    id: i32,
    schedule_id: Option<i32>,
    s3_source_id: i32,
    metadata: String,
    started_at: DateTime<Utc>,
    service_id: Option<i32>,
}

/// What exists and what succeeded, for the failures under judgement.
#[derive(Debug, Default)]
struct Recoveries {
    schedules: HashSet<i32>,
    services: HashSet<i32>,
    s3_sources: HashSet<i32>,
    /// Start of the newest success of each subject.
    successes: HashMap<Subject, DateTime<Utc>>,
}

impl Recoveries {
    /// Count `candidate` as a success of `subject` if it is one.
    fn add(&mut self, subject: Subject, candidate: &Candidate) {
        let success = BackupScope::of_row(
            &candidate.metadata,
            candidate.schedule_id,
            candidate.s3_source_id,
            candidate.started_at,
            candidate.service_id,
        );
        let Some(success) = success.filter(|success| success.is_of(subject)) else {
            return;
        };
        let newest = self.successes.entry(subject).or_insert(success.started_at);
        *newest = (*newest).max(success.started_at);
    }

    /// Whether the condition behind `failure` is over.
    fn ended(&self, failure: &BackupScope) -> bool {
        let deleted = match failure.target {
            BackupTarget::Service(service_id) => !self.services.contains(&service_id),
            BackupTarget::ControlPlane => false,
        } || match failure.origin() {
            Origin::Schedule(schedule_id) => !self.schedules.contains(&schedule_id),
            Origin::S3Source(s3_source_id) => !self.s3_sources.contains(&s3_source_id),
        };
        deleted
            || self
                .successes
                .get(&failure.subject())
                .is_some_and(|started_at| *started_at > failure.started_at)
    }
}

/// Which of `ids` exist.
async fn existing<E: EntityTrait>(
    db: &DatabaseConnection,
    id_column: E::Column,
    ids: HashSet<i32>,
    operation: &'static str,
) -> Result<HashSet<i32>, BackupAlarmError> {
    let ids: Vec<i32> = ids.into_iter().collect();
    let mut found = HashSet::new();
    for batch in ids.chunks(BATCH) {
        found.extend(
            E::find()
                .select_only()
                .column(id_column)
                .filter(id_column.is_in(batch.iter().copied()))
                .into_tuple::<i32>()
                .all(db)
                .await
                .map_err(database_error(operation))?,
        );
    }
    Ok(found)
}

/// Completed backups to read: those of `subject` that started after `after`
/// and, past the first page, come before the row (its start and id) `before`.
#[derive(Debug, Clone, Copy)]
struct Lookup {
    subject: Subject,
    after: DateTime<Utc>,
    before: Option<(DateTime<Utc>, i32)>,
}

/// The newest completed backups that may be what each of `lookups` asks for, at
/// most [`CANDIDATES_PER_LOOKUP`] rows each.
///
/// [`Recoveries::add`] decides what `metadata` says. Here it is only matched as
/// text, to find the rows run on behalf of a schedule: casting the text column
/// would let one malformed row fail the whole sweep.
async fn candidates(db: &DatabaseConnection, lookups: &[Lookup]) -> Result<Vec<Candidate>, DbErr> {
    let mut rows = Vec::with_capacity(lookups.len());
    let mut values: Vec<DbValue> = Vec::with_capacity(lookups.len() * 6);
    for (index, lookup) in lookups.iter().enumerate() {
        let (origin, target) = lookup.subject;
        let first = values.len() + 1;
        rows.push(format!(
            "({index}, ${}::integer, ${}::integer, ${}::integer, ${}::timestamptz, \
             ${}::timestamptz, ${}::integer)",
            first,
            first + 1,
            first + 2,
            first + 3,
            first + 4,
            first + 5,
        ));
        let (schedule_id, s3_source_id) = match origin {
            Origin::Schedule(schedule_id) => (Some(schedule_id), None),
            Origin::S3Source(s3_source_id) => (None, Some(s3_source_id)),
        };
        values.extend([
            schedule_id.into(),
            s3_source_id.into(),
            target.service_id().into(),
            lookup.after.into(),
            lookup.before.map(|(started_at, _)| started_at).into(),
            lookup.before.map(|(_, id)| id).into(),
        ]);
    }
    let sql = format!(
        r#"SELECT l.lookup, c.*
           FROM (VALUES {rows}) AS l(lookup, schedule_id, s3_source_id, service_id, after,
                                     before_start, before_id)
           CROSS JOIN LATERAL (
               SELECT b.id, b.schedule_id, b.s3_source_id, b.metadata, b.started_at,
                      child.service_id
               FROM backups b
               LEFT JOIN external_service_backups child ON child.backup_id = b.id
               WHERE b.state = 'completed'
                 AND b.started_at > l.after
                 AND (l.before_id IS NULL
                      OR (b.started_at, b.id) < (l.before_start, l.before_id))
                 AND child.service_id IS NOT DISTINCT FROM l.service_id
                 AND (b.s3_source_id = l.s3_source_id
                      OR b.schedule_id = l.schedule_id
                      OR (b.schedule_id IS NULL
                          AND b.metadata ~ ('"{ON_BEHALF_OF_SCHEDULE}"[[:space:]]*:[[:space:]]*'
                                              || l.schedule_id || '[[:space:]]*[,}}]')))
               ORDER BY b.started_at DESC, b.id DESC
               LIMIT {CANDIDATES_PER_LOOKUP}
           ) c"#,
        rows = rows.join(", "),
    );
    db.query_all(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        values,
    ))
    .await?
    .iter()
    .map(|row| Candidate::from_query_result(row, ""))
    .collect()
}

/// Read what decides whether `failures` are over.
async fn recoveries(
    db: &DatabaseConnection,
    failures: &[BackupScope],
) -> Result<Recoveries, BackupAlarmError> {
    let mut schedules = HashSet::new();
    let mut s3_sources = HashSet::new();
    let mut services = HashSet::new();
    let mut oldest: HashMap<Subject, DateTime<Utc>> = HashMap::new();
    for failure in failures {
        match failure.origin() {
            Origin::Schedule(schedule_id) => schedules.insert(schedule_id),
            Origin::S3Source(s3_source_id) => s3_sources.insert(s3_source_id),
        };
        services.extend(failure.target.service_id());
        let after = oldest
            .entry(failure.subject())
            .or_insert(failure.started_at);
        *after = (*after).min(failure.started_at);
    }

    let mut recoveries = Recoveries {
        schedules: existing::<backup_schedules::Entity>(
            db,
            backup_schedules::Column::Id,
            schedules,
            "read the schedules",
        )
        .await?,
        services: existing::<external_services::Entity>(
            db,
            external_services::Column::Id,
            services,
            "read the services",
        )
        .await?,
        s3_sources: existing::<s3_sources::Entity>(
            db,
            s3_sources::Column::Id,
            s3_sources,
            "read the S3 sources",
        )
        .await?,
        successes: HashMap::new(),
    };
    let mut lookups: Vec<Lookup> = oldest
        .into_iter()
        .map(|(subject, after)| Lookup {
            subject,
            after,
            before: None,
        })
        .collect();
    while !lookups.is_empty() {
        let mut older = Vec::new();
        for batch in lookups.chunks(BATCH) {
            let candidates = candidates(db, batch)
                .await
                .map_err(database_error("read the completed backups"))?;
            let mut pages: HashMap<usize, (usize, (DateTime<Utc>, i32))> = HashMap::new();
            for candidate in &candidates {
                let index = usize::try_from(candidate.lookup).ok();
                let Some((index, lookup)) = index.and_then(|i| Some((i, batch.get(i)?))) else {
                    continue;
                };
                recoveries.add(lookup.subject, candidate);
                let row = (candidate.started_at, candidate.id);
                let (rows, last) = pages.entry(index).or_insert((0, row));
                *rows += 1;
                *last = (*last).min(row);
            }
            // The first success found is the newest. Go on while there is none.
            older.extend(pages.into_iter().filter_map(|(index, (rows, last))| {
                let lookup = batch.get(index)?;
                let go_on = rows == CANDIDATES_PER_LOOKUP
                    && !recoveries.successes.contains_key(&lookup.subject);
                go_on.then_some(Lookup {
                    before: Some(last),
                    ..*lookup
                })
            }));
        }
        lookups = older;
    }
    Ok(recoveries)
}

/// Close the open backup-failed alarms whose condition is over (see the module
/// documentation), at most [`MAX_CLOSED_PER_PASS`] of them, oldest first. Returns
/// the ids of the closed ones. Safe to repeat: a failed pass closes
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

    let mut backups: HashMap<i32, backups::Model> = HashMap::new();
    for batch in backup_ids.chunks(BATCH) {
        let rows = backups::Entity::find()
            .filter(backups::Column::Id.is_in(batch.iter().copied()))
            .all(db)
            .await
            .map_err(database_error("read the failed backups"))?;
        backups.extend(rows.into_iter().map(|backup| (backup.id, backup)));
    }
    let services = children_services(db, &backup_ids)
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

    let mut ended: Vec<alarms::Model> = failures
        .into_iter()
        .filter(|(_, failure)| match failure {
            Failure::Of(scope) => recoveries.ended(scope),
            Failure::BackupDeleted => true,
            Failure::Unknown => false,
        })
        .map(|(alarm, _)| alarm)
        .collect();
    ended.sort_by_key(|alarm| alarm.id);
    ended.truncate(MAX_CLOSED_PER_PASS);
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
