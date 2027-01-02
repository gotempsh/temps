// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native external cron monitoring. Wire adapters submit check-ins; this service
//! owns schedules, run state and deadlines independently of any SDK protocol.
pub mod handlers;
mod management;
pub use management::*;

use chrono::{DateTime, Datelike, Duration, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    FromQueryResult, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::{str::FromStr, sync::Arc};

#[derive(Debug, thiserror::Error)]
pub enum CronMonitorError {
    #[error("Invalid cron monitor: {reason}")]
    Invalid { reason: String },
    #[error("Cron monitor limit reached")]
    Limit,
    #[error("Cron monitor {monitor_id} was not found in project {project_id}")]
    NotFound { project_id: i32, monitor_id: i32 },
    #[error(
        "Cron monitor '{slug}' already exists in project {project_id} {}",
        environment_phrase(*.environment_id)
    )]
    Conflict {
        slug: String,
        project_id: i32,
        environment_id: Option<i32>,
    },
    #[error("Cron monitor {monitor_id} in project {project_id} was configured since it was read; review its configuration before changing it")]
    AlreadyConfigured { project_id: i32, monitor_id: i32 },
    #[error("{}", scope_not_found_message(*.project_id, *.environment_id))]
    ScopeNotFound {
        project_id: i32,
        environment_id: Option<i32>,
    },
    #[error("Stored cron monitor {monitor_id} has invalid configuration")]
    StoredConfiguration { monitor_id: i32 },
    #[error(transparent)]
    Alarm(CronOperationError<crate::AlarmError>),
    #[error(transparent)]
    Database(CronOperationError<DbErr>),
}
fn environment_phrase(environment_id: Option<i32>) -> String {
    match environment_id {
        Some(id) => format!("for environment {id}"),
        None => "with no environment".to_string(),
    }
}

fn scope_not_found_message(project_id: i32, environment_id: Option<i32>) -> String {
    match environment_id {
        Some(id) => format!("Environment {id} not found in project {project_id}"),
        None => format!("Project {project_id} not found"),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Cron monitoring operation '{operation}' failed for project {project_id:?}, monitor {monitor_id:?}: {source}")]
pub struct CronOperationError<E: std::error::Error + 'static> {
    pub operation: &'static str,
    pub project_id: Option<i32>,
    pub monitor_id: Option<i32>,
    #[source]
    pub source: E,
}
impl From<DbErr> for CronMonitorError {
    fn from(source: DbErr) -> Self {
        Self::Database(CronOperationError {
            operation: "execute storage operation",
            project_id: None,
            monitor_id: None,
            source,
        })
    }
}
impl From<crate::AlarmError> for CronMonitorError {
    fn from(source: crate::AlarmError) -> Self {
        Self::Alarm(CronOperationError {
            operation: "synchronize alarm",
            project_id: None,
            monitor_id: None,
            source,
        })
    }
}
impl CronMonitorError {
    fn with_context(
        mut self,
        operation: &'static str,
        project: Option<i32>,
        monitor: Option<i32>,
    ) -> Self {
        match &mut self {
            Self::Database(error) => {
                error.operation = operation;
                error.project_id = error.project_id.or(project);
                error.monitor_id = error.monitor_id.or(monitor);
            }
            Self::Alarm(error) => {
                error.operation = operation;
                error.project_id = error.project_id.or(project);
                error.monitor_id = error.monitor_id.or(monitor);
            }
            _ => {}
        }
        self
    }

    /// Check-in IDs make uncertain commits safe to retry. Deterministic schema,
    /// constraint and conversion failures remain server errors without retry hints.
    pub fn is_retryable(&self) -> bool {
        use sea_orm::{sqlx::Error as SqlxError, RuntimeErr};
        let Self::Database(error) = self else {
            return false;
        };
        match &error.source {
            DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => true,
            DbErr::Query(RuntimeErr::SqlxError(error))
            | DbErr::Exec(RuntimeErr::SqlxError(error)) => match error {
                SqlxError::Database(error) => error.code().is_some_and(|code| {
                    code.starts_with("08")
                        || [
                            "40001", "40P01", "55P03", "57014", "53300", "53400", "57P01", "57P02",
                            "57P03", "42P01",
                        ]
                        .contains(&code.as_ref())
                }),
                SqlxError::Io(_)
                | SqlxError::Tls(_)
                | SqlxError::PoolTimedOut
                | SqlxError::PoolClosed => true,
                _ => false,
            },
            _ => false,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MonitorSchedule {
    Crontab { value: String },
    Interval { value: u32, unit: String },
}
/// Settings of a cron monitor. Every field but `schedule` has a default; on
/// `PATCH` the fields given are merged into the stored ones.
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MonitorConfig {
    /// A five-field crontab (`minute hour day-of-month month day-of-week`),
    /// or an interval of `minute`, `hour`, `day` or `week` units, at most one
    /// year long.
    pub schedule: MonitorSchedule,
    /// IANA time zone the crontab is read in, e.g. `UTC` or `Europe/Madrid`.
    /// Defaults to `UTC`.
    #[serde(default = "utc")]
    pub timezone: String,
    /// Minutes a check-in may be late before the run counts as missed,
    /// 1–40320. Defaults to 1.
    #[serde(default = "margin", deserialize_with = "saturating_u32")]
    #[schema(minimum = 1, maximum = 40320)]
    pub checkin_margin: u32,
    /// Minutes a run may stay in progress before it counts as failed,
    /// 1–40320. Defaults to 30.
    #[serde(default = "runtime", deserialize_with = "saturating_u32")]
    #[schema(minimum = 1, maximum = 40320)]
    pub max_runtime: u32,
    /// Consecutive failures that open an issue, 1–100. Defaults to 1.
    #[serde(default = "one", deserialize_with = "saturating_u32")]
    #[schema(minimum = 1, maximum = 100)]
    pub failure_issue_threshold: u32,
    /// Consecutive successes that resolve it, 1–100. Defaults to 1.
    #[serde(default = "one", deserialize_with = "saturating_u32")]
    #[schema(minimum = 1, maximum = 100)]
    pub recovery_threshold: u32,
    /// Severity of the alarm raised when the monitor fails: `info`, `warning`
    /// or `critical`. Defaults to `warning`.
    #[serde(default, skip_serializing_if = "MonitorSeverity::is_default")]
    pub severity: MonitorSeverity,
}

/// Severity of a failing cron monitor's alarm, which notification routes
/// filter on.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MonitorSeverity {
    Info,
    #[default]
    Warning,
    Critical,
}
impl MonitorSeverity {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    /// How `cron_monitors.alarm_severity` and `pending_alarm_severity` store
    /// it.
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
    /// The severity a column stores, `None` for one this server cannot read.
    fn recorded(stored: &str) -> Option<Self> {
        [Self::Info, Self::Warning, Self::Critical]
            .into_iter()
            .find(|severity| severity.as_str() == stored)
    }
}
impl MonitorConfig {
    /// What `cron_monitors.config` stores: everything but the severity, which
    /// has its own column (`alarm_severity`). A release that predates the
    /// severity refuses a configuration naming it, and with it the monitor's
    /// check-ins and the project's list, so it must never be in there.
    fn stored_json(&self) -> Result<serde_json::Value, CronMonitorError> {
        serde_json::to_value(Self {
            severity: MonitorSeverity::default(),
            ..self.clone()
        })
        .map_err(|error| CronMonitorError::Invalid {
            reason: format!("configuration could not be encoded: {error}"),
        })
    }
}
impl From<MonitorSeverity> for crate::AlarmSeverity {
    fn from(severity: MonitorSeverity) -> Self {
        match severity {
            MonitorSeverity::Info => Self::Info,
            MonitorSeverity::Warning => Self::Warning,
            MonitorSeverity::Critical => Self::Critical,
        }
    }
}
fn utc() -> String {
    "UTC".into()
}
fn margin() -> u32 {
    1
}
fn runtime() -> u32 {
    30
}
fn one() -> u32 {
    1
}

/// Read an integer limit without failing on one too large for `u32`: it
/// saturates, so validation reports the field and its range (400) instead
/// of the request failing to deserialize (422). A negative value reads as 0,
/// which is out of every range for the same reason.
fn saturating_u32<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    struct Saturating;
    impl serde::de::Visitor<'_> for Saturating {
        type Value = u32;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a non-negative integer")
        }
        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<u32, E> {
            Ok(u32::try_from(value).unwrap_or(u32::MAX))
        }
        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<u32, E> {
            Ok(u32::try_from(value).unwrap_or(if value < 0 { 0 } else { u32::MAX }))
        }
        fn visit_u128<E: serde::de::Error>(self, _value: u128) -> Result<u32, E> {
            Ok(u32::MAX)
        }
    }
    deserializer.deserialize_u64(Saturating)
}

fn saturating_u32_opt<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    #[derive(Deserialize)]
    struct Wrapped(#[serde(deserialize_with = "saturating_u32")] u32);
    Ok(Option::<Wrapped>::deserialize(deserializer)?.map(|Wrapped(value)| value))
}

/// The `config` of a `PATCH`: the fields given replace the stored ones, the
/// others are kept. `schedule` is required only when the monitor has no
/// configuration yet (one created by an SDK check-in without a schedule).
#[derive(Clone, Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MonitorConfigPatch {
    pub schedule: Option<MonitorSchedule>,
    pub timezone: Option<String>,
    #[serde(default, deserialize_with = "saturating_u32_opt")]
    #[schema(minimum = 1, maximum = 40320)]
    pub checkin_margin: Option<u32>,
    #[serde(default, deserialize_with = "saturating_u32_opt")]
    #[schema(minimum = 1, maximum = 40320)]
    pub max_runtime: Option<u32>,
    #[serde(default, deserialize_with = "saturating_u32_opt")]
    #[schema(minimum = 1, maximum = 100)]
    pub failure_issue_threshold: Option<u32>,
    #[serde(default, deserialize_with = "saturating_u32_opt")]
    #[schema(minimum = 1, maximum = 100)]
    pub recovery_threshold: Option<u32>,
    pub severity: Option<MonitorSeverity>,
}

impl MonitorConfigPatch {
    /// Merge into the stored configuration (or the defaults, when there is
    /// none and the patch brings a schedule).
    pub fn apply(self, stored: Option<MonitorConfig>) -> Result<MonitorConfig, CronMonitorError> {
        let mut config = match (stored, self.schedule) {
            (Some(mut stored), schedule) => {
                if let Some(schedule) = schedule {
                    stored.schedule = schedule;
                }
                stored
            }
            (None, Some(schedule)) => MonitorConfig {
                schedule,
                timezone: utc(),
                checkin_margin: margin(),
                max_runtime: runtime(),
                failure_issue_threshold: one(),
                recovery_threshold: one(),
                severity: MonitorSeverity::default(),
            },
            (None, None) => {
                return Err(CronMonitorError::Invalid {
                    reason: "the monitor has no configuration yet, so config.schedule is required"
                        .into(),
                })
            }
        };
        if let Some(timezone) = self.timezone {
            config.timezone = timezone;
        }
        if let Some(value) = self.checkin_margin {
            config.checkin_margin = value;
        }
        if let Some(value) = self.max_runtime {
            config.max_runtime = value;
        }
        if let Some(value) = self.failure_issue_threshold {
            config.failure_issue_threshold = value;
        }
        if let Some(value) = self.recovery_threshold {
            config.recovery_threshold = value;
        }
        if let Some(value) = self.severity {
            config.severity = value;
        }
        Ok(config)
    }
}

/// Longest interval schedule: one year.
const MAX_INTERVAL_MINUTES: i64 = 525_600;
const MAX_CRONTAB_CHARS: usize = 128;

fn out_of_range(field: &str, value: u32, min: u32, max: u32, unit: &str) -> CronMonitorError {
    let got = if value == u32::MAX {
        "a larger value".to_string()
    } else {
        value.to_string()
    };
    CronMonitorError::Invalid {
        reason: format!("{field} must be between {min} and {max}{unit}; got {got}"),
    }
}

impl MonitorConfig {
    pub fn validate(&self, now: DateTime<Utc>) -> Result<(), CronMonitorError> {
        for (field, value, max, unit) in [
            ("checkin_margin", self.checkin_margin, 40320, " minutes"),
            ("max_runtime", self.max_runtime, 40320, " minutes"),
            (
                "failure_issue_threshold",
                self.failure_issue_threshold,
                100,
                "",
            ),
            ("recovery_threshold", self.recovery_threshold, 100, ""),
        ] {
            if !(1..=max).contains(&value) {
                return Err(out_of_range(field, value, 1, max, unit));
            }
        }
        self.next_after(now)?;
        Ok(())
    }
    fn next_after(&self, now: DateTime<Utc>) -> Result<DateTime<Utc>, CronMonitorError> {
        let invalid = |reason: String| CronMonitorError::Invalid { reason };
        let tz = chrono_tz::Tz::from_str(&self.timezone).map_err(|_| {
            invalid(format!(
                "timezone '{}' is not an IANA time zone name; use one such as 'UTC' or \
                 'Europe/Madrid'",
                self.timezone
            ))
        })?;
        match &self.schedule {
            MonitorSchedule::Crontab { value } => {
                let length = value.chars().count();
                if length > MAX_CRONTAB_CHARS {
                    return Err(invalid(format!(
                        "crontab is {length} characters; at most {MAX_CRONTAB_CHARS}"
                    )));
                }
                let fields = value.split_whitespace().count();
                if fields != 5 {
                    return Err(invalid(format!(
                        "crontab '{value}' has {fields} field(s); use exactly five: minute hour \
                         day-of-month month day-of-week (seconds and years are not supported)"
                    )));
                }
                let local = now.with_timezone(&tz);
                // Restrict search to eight years instead of letting impossible
                // public-DSN schedules scan millennia. Includes leap-day cycles.
                let year = local.year();
                let schedule = croner::Cron::from_str(&format!("0 {value} {year}-{}", year + 8))
                    .map_err(|error| invalid(format!("crontab '{value}' is invalid: {error}")))?;
                schedule
                    .find_next_occurrence(&local, false)
                    .map(|v| v.with_timezone(&Utc))
                    .map_err(|_| {
                        invalid(format!(
                            "crontab '{value}' never runs in the next eight years"
                        ))
                    })
            }
            MonitorSchedule::Interval { value, unit } => {
                let minutes = match unit.as_str() {
                    "minute" => 1,
                    "hour" => 60,
                    "day" => 1440,
                    "week" => 10080,
                    other => {
                        return Err(invalid(format!(
                        "interval unit '{other}' is not supported; use minute, hour, day or week"
                    )))
                    }
                };
                if *value == 0 {
                    return Err(invalid("interval value must be at least 1".into()));
                }
                let total = i64::from(*value) * minutes;
                if total > MAX_INTERVAL_MINUTES {
                    return Err(invalid(format!(
                        "an interval of {value} {unit}(s) is longer than the maximum of one year \
                         ({MAX_INTERVAL_MINUTES} minutes)"
                    )));
                }
                Ok(now + Duration::minutes(total))
            }
        }
    }
}
#[derive(Clone, Debug)]
pub struct MonitorCheckIn {
    pub id: String,
    pub slug: String,
    pub status: String,
    pub duration: Option<f64>,
    pub config: Option<MonitorConfig>,
    pub release: Option<String>,
    pub environment: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
}
impl MonitorCheckIn {
    pub fn validate(&self, now: DateTime<Utc>) -> Result<(), CronMonitorError> {
        if self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            || self.slug.is_empty()
            || self.slug.len() > 128
            || !self
                .slug
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            || !["in_progress", "ok", "error"].contains(&self.status.as_str())
            || self
                .duration
                .is_some_and(|v| !v.is_finite() || !(0.0..=31536000.0).contains(&v))
            || [&self.release, &self.environment].iter().any(|v| {
                v.as_ref()
                    .is_some_and(|s| s.len() > 256 || s.contains('\0'))
            })
        {
            return Err(CronMonitorError::Invalid {
                reason: "check-in fields exceed supported limits".into(),
            });
        }
        for (id, len) in [(&self.trace_id, 32), (&self.span_id, 16)] {
            if id.as_ref().is_some_and(|s| {
                s.len() != len
                    || !s.bytes().all(|c| c.is_ascii_hexdigit())
                    || s.bytes().all(|c| c == b'0')
            }) {
                return Err(CronMonitorError::Invalid {
                    reason: "invalid trace context".into(),
                });
            }
        }
        if let Some(config) = &self.config {
            config.validate(now)?;
        }
        Ok(())
    }
}
#[derive(Debug, Serialize, FromQueryResult)]
pub struct CronMonitor {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub slug: String,
    pub config: serde_json::Value,
    pub status: String,
    pub consecutive_failures: i32,
    pub consecutive_successes: i32,
    pub next_expected_at: DateTime<Utc>,
    pub next_check_at: DateTime<Utc>,
    pub last_check_in_at: Option<DateTime<Utc>>,
    pub enabled: bool,
    pub managed_config: bool,
    pub alarm_id: Option<i32>,
    /// The configured severity; see [`CronMonitor::configured_severity`].
    pub alarm_severity: Option<String>,
}
impl CronMonitor {
    /// The severity the monitor's alarms are raised at; `warning` when none
    /// is stored, or one this server cannot read, so an alarm is never
    /// blocked by it.
    fn configured_severity(&self) -> MonitorSeverity {
        self.alarm_severity
            .as_deref()
            .and_then(MonitorSeverity::recorded)
            .unwrap_or_default()
    }
    /// The stored configuration, `None` while there is none.
    fn stored_config(&self) -> Result<Option<MonitorConfig>, CronMonitorError> {
        if self.config.is_null() {
            return Ok(None);
        }
        let config =
            serde_json::from_value::<MonitorConfig>(self.config.clone()).map_err(|_| {
                CronMonitorError::StoredConfiguration {
                    monitor_id: self.id,
                }
            })?;
        Ok(Some(MonitorConfig {
            severity: self.configured_severity(),
            ..config
        }))
    }
}
#[derive(Debug, Serialize, FromQueryResult, utoipa::ToSchema)]
pub struct CronMonitorRun {
    pub id: i64,
    pub monitor_id: i32,
    pub check_in_id: String,
    pub status: String,
    #[schema(value_type = String, format = DateTime)]
    pub started_at: DateTime<Utc>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<DateTime<Utc>>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub deadline_at: Option<DateTime<Utc>>,
    pub duration: Option<f64>,
    pub release: Option<String>,
    pub environment: Option<String>,
    pub deployment_id: Option<i32>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
}
/// How long missed-run detection waits before looking again at a monitor
/// whose stored schedule cannot be evaluated.
const UNEVALUABLE_MONITOR_RETRY_MINUTES: i64 = 60;

fn sql(text: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Postgres, text, values)
}

/// SQL condition that a monitor's project, and its environment when it has
/// one, are not deleted, given the expressions of their IDs.
fn live_scope(project: &str, environment: &str) -> String {
    format!("EXISTS(SELECT 1 FROM projects WHERE id={project} AND NOT is_deleted AND deleted_at IS NULL) AND ({environment} IS NULL OR EXISTS(SELECT 1 FROM environments WHERE id={environment} AND project_id={project} AND deleted_at IS NULL))")
}
/// The monitors a transaction recorded a failure of, each with the severity
/// of the first failure that left it failing since it last recovered in that
/// transaction: `None` when no failure did, or a recovery followed it.
type RecordedFailures = std::collections::BTreeMap<i32, Option<MonitorSeverity>>;

#[derive(Debug, Default)]
pub struct CheckInIngestResult {
    pub accepted: u64,
    pub pending_configuration: u64,
}

pub struct CronMonitorService {
    db: Arc<DatabaseConnection>,
}
impl CronMonitorService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }
    /// Whether `project`, and `environment` when there is one, are not deleted.
    async fn scope_is_live<C: ConnectionTrait>(
        db: &C,
        project: i32,
        environment: Option<i32>,
    ) -> Result<bool, DbErr> {
        Ok(db
            .query_one(sql(
                &format!("SELECT 1 AS live WHERE {}", live_scope("$1", "$2::int")),
                vec![project.into(), environment.into()],
            ))
            .await?
            .is_some())
    }
    /// At most 100 check-ins in one transaction, 100 monitors per project and
    /// 10000 retained runs per monitor. Replays of a terminal ID are no-ops.
    pub async fn ingest(
        &self,
        project: i32,
        environment: Option<i32>,
        deployment: Option<i32>,
        items: Vec<MonitorCheckIn>,
    ) -> Result<u64, CronMonitorError> {
        Ok(self
            .ingest_report(project, environment, deployment, items)
            .await?
            .accepted)
    }
    pub async fn ingest_report(
        &self,
        project: i32,
        environment: Option<i32>,
        deployment: Option<i32>,
        items: Vec<MonitorCheckIn>,
    ) -> Result<CheckInIngestResult, CronMonitorError> {
        self.ingest_report_at(project, environment, deployment, items, Utc::now())
            .await
    }
    pub async fn ingest_at(
        &self,
        project: i32,
        environment: Option<i32>,
        deployment: Option<i32>,
        items: Vec<MonitorCheckIn>,
        now: DateTime<Utc>,
    ) -> Result<u64, CronMonitorError> {
        Ok(self
            .ingest_report_at(project, environment, deployment, items, now)
            .await?
            .accepted)
    }
    async fn ingest_report_at(
        &self,
        project: i32,
        environment: Option<i32>,
        deployment: Option<i32>,
        items: Vec<MonitorCheckIn>,
        now: DateTime<Utc>,
    ) -> Result<CheckInIngestResult, CronMonitorError> {
        async {
        if items.len() > 100 {
            return Err(CronMonitorError::Limit);
        }
        for item in &items {
            item.validate(now)?;
        }
        let tx = self.db.begin().await?;
        // Serialize project admission and monitor creation across server instances.
        tx.execute(sql(
            "SELECT pg_advisory_xact_lock(1936027246, $1)",
            vec![project.into()],
        ))
        .await?;
        // The service itself enforces ownership, including callers outside DSN ingress.
        let owned=tx.query_one(sql("SELECT id FROM projects WHERE id=$1 AND is_deleted=FALSE AND deleted_at IS NULL AND ($2::int IS NULL OR EXISTS(SELECT 1 FROM environments WHERE id=$2 AND project_id=$1 AND deleted_at IS NULL)) AND ($3::int IS NULL OR EXISTS(SELECT 1 FROM deployments WHERE id=$3 AND project_id=$1 AND ($2::int IS NULL OR environment_id=$2)))",vec![project.into(),environment.into(),deployment.into()])).await?;
        if owned.is_none() {
            return Err(CronMonitorError::Invalid { reason: "invalid project/environment/deployment ownership".into() });
        }
        let mut pending = std::collections::BTreeMap::<i32, u64>::new();
        let mut failures = RecordedFailures::new();
        for item in &items {
            let mut monitor=CronMonitor::find_by_statement(sql("SELECT * FROM cron_monitors WHERE project_id=$1 AND environment_id IS NOT DISTINCT FROM $2 AND slug=$3 FOR UPDATE", vec![project.into(),environment.into(),item.slug.clone().into()])).one(&tx).await?;
            if monitor.is_none() {
                let count = tx
                    .query_one(sql(
                        "SELECT count(*) AS n FROM cron_monitors WHERE project_id=$1",
                        vec![project.into()],
                    ))
                    .await?
                    .ok_or_else(|| DbErr::Custom("monitor count missing".into()))?
                    .try_get::<i64>("", "n")?;
                if count >= 100 {
                    return Err(CronMonitorError::Limit);
                }
                // Completions can arrive before the SDK's start/configuration.
                // Preserve them without inventing a schedule or runtime limit.
                let parked = chrono::DateTime::parse_from_rfc3339("9999-12-31T00:00:00Z")
                    .map_err(|_| DbErr::Custom("invalid parked deadline".into()))?
                    .with_timezone(&Utc);
                let (next, due) = match item.config.as_ref() {
                    Some(config) => {
                        let next = config.next_after(now)?;
                        (
                            next,
                            next + Duration::minutes(i64::from(config.checkin_margin)),
                        )
                    }
                    None => (parked, parked),
                };
                monitor=CronMonitor::find_by_statement(sql("INSERT INTO cron_monitors(project_id,environment_id,slug,config,next_expected_at,next_check_at,last_check_in_at,status,alarm_severity) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING *",vec![project.into(),environment.into(),item.slug.clone().into(),item.config.as_ref().map_or(Ok(serde_json::Value::Null), MonitorConfig::stored_json)?.into(),next.into(),due.into(),now.into(),(if item.config.is_some(){"unknown"}else{"unconfigured"}).into(),item.config.as_ref().map(|config| config.severity.as_str()).into()])).one(&tx).await?;
            }
            let mut monitor =
                monitor.ok_or_else(|| DbErr::Custom("monitor missing after insert".into()))?;
            let mut config = match monitor.stored_config() {
                Ok(config) => config,
                // The SDK configures this monitor: a check-in carrying a
                // valid configuration replaces one that does not decode,
                // through the configure branch below. Without one, or for
                // a monitor configured in Temps, the stored one is an error.
                Err(_) if !monitor.managed_config && item.config.is_some() => None,
                Err(error) => return Err(error),
            };
            let was_unconfigured = config.is_none();
            // Configure before checking terminal immutability: a late start must
            // configure the monitor even when its completion is already stored.
            if was_unconfigured && !monitor.managed_config {
                if let Some(updated) = &item.config {
                    Self::configure_monitor(&tx, &mut monitor, updated, now).await?;
                    config = Some(updated.clone());
                }
            }
            if let Some(config) = &config {
                Self::initialize_deadlines(&tx, monitor.id, config).await?;
                if monitor.enabled {
                    // A stored schedule this build cannot evaluate skips only
                    // the missed-start check, so the check-in is still stored
                    // and a new schedule it carries replaces the old one below.
                    let next = config.next_after(now).ok();
                    Self::evaluate_deadlines(&tx, &monitor, config, next, now, &mut failures)
                        .await?;
                }
                Self::reschedule(&tx, monitor.id, config).await?;
                pending.remove(&monitor.id);
            } else {
                *pending.entry(monitor.id).or_default() += 1;
            }
            let run = CronMonitorRun::find_by_statement(sql(
                "SELECT * FROM cron_monitor_runs WHERE monitor_id=$1 AND check_in_id=$2",
                vec![monitor.id.into(), item.id.clone().into()],
            ))
            .one(&tx)
            .await?;
            if let Some(run) = &run {
                // A monitor may have more overdue runs than the worker page.
                // Always enforce this check-in's own deadline before accepting
                // a completion, even when it falls beyond that bounded page.
                let deadline = run.deadline_at.or_else(|| {
                    config.as_ref().map(|config| {
                        run.started_at + Duration::minutes(i64::from(config.max_runtime))
                    })
                });
                if monitor.enabled
                    && run.status == "in_progress"
                    && deadline.is_some_and(|at| at <= now)
                {
                    tx.execute(sql("UPDATE cron_monitor_runs SET status='timeout',finished_at=$2,deadline_at=NULL WHERE id=$1",vec![run.id.into(),now.into()])).await?;
                    let configured =
                        config
                            .as_ref()
                            .ok_or(CronMonitorError::StoredConfiguration {
                                monitor_id: monitor.id,
                            })?;
                    Self::record_result(&tx, monitor.id, false, configured, 1, &mut failures)
                        .await?;
                    Self::reschedule(&tx, monitor.id, configured).await?;
                    continue;
                }
                // Terminals are immutable, including conflicting SDK retries and
                // late starts after a completion or a server-detected timeout.
                if run.status != "in_progress" || item.status == "in_progress" {
                    continue;
                }
            }
            if !was_unconfigured && !monitor.managed_config {
                if let Some(updated) = &item.config {
                    Self::configure_monitor(&tx, &mut monitor, updated, now).await?;
                    config = Some(updated.clone());
                }
            }
            if run.is_none() {
                Self::reserve_run_slot(&tx, monitor.id).await?;
                tx.execute(sql("INSERT INTO cron_monitor_runs(monitor_id,check_in_id,status,started_at,finished_at,deadline_at,duration,release,environment,deployment_id,trace_id,span_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",vec![monitor.id.into(),item.id.clone().into(),item.status.clone().into(),now.into(),(if item.status=="in_progress" {None} else {Some(now)}).into(),(if item.status=="in_progress" {config.as_ref().map(|config|now+Duration::minutes(i64::from(config.max_runtime)))} else {None}).into(),item.duration.into(),item.release.clone().into(),item.environment.clone().into(),deployment.into(),item.trace_id.clone().into(),item.span_id.clone().into()])).await?;
            } else {
                tx.execute(sql("UPDATE cron_monitor_runs SET status=$3,finished_at=$4,deadline_at=NULL,duration=$5,release=COALESCE($6,release),environment=COALESCE($7,environment),trace_id=COALESCE($8,trace_id),span_id=COALESCE($9,span_id) WHERE monitor_id=$1 AND check_in_id=$2",vec![monitor.id.into(),item.id.clone().into(),item.status.clone().into(),now.into(),item.duration.into(),item.release.clone().into(),item.environment.clone().into(),item.trace_id.clone().into(),item.span_id.clone().into()])).await?;
            }
            if item.status != "in_progress" {
                if let Some(config) = &config {
                    Self::record_result(
                        &tx,
                        monitor.id,
                        item.status == "ok",
                        config,
                        1,
                        &mut failures,
                    )
                    .await?;
                } else {
                    tx.execute(sql("UPDATE cron_monitors SET consecutive_failures=CASE WHEN $2 THEN 0 ELSE LEAST(consecutive_failures+1,1000000) END,consecutive_successes=CASE WHEN $2 THEN LEAST(consecutive_successes+1,1000000) ELSE 0 END,status='unconfigured' WHERE id=$1 AND enabled",vec![monitor.id.into(),(item.status=="ok").into()])).await?;
                }
            }
            if let Some(config) = &config {
                // Paired completions do not shift the next expected start, and
                // neither does a check-in to a monitor whose stored schedule
                // cannot be evaluated: missed-run detection defers it until
                // the schedule is updated.
                let next = config.next_after(now).ok();
                tx.execute(sql("UPDATE cron_monitors SET last_check_in_at=$2,next_expected_at=CASE WHEN $4 AND $3::timestamptz IS NOT NULL THEN $3 ELSE next_expected_at END WHERE id=$1",vec![monitor.id.into(),now.into(),next.into(),(run.is_none()||(!monitor.managed_config && item.config.is_some())).into()])).await?;
                Self::reschedule(&tx, monitor.id, config).await?;
            } else {
                tx.execute(sql(
                    "UPDATE cron_monitors SET last_check_in_at=$2 WHERE id=$1",
                    vec![monitor.id.into(), now.into()],
                ))
                .await?;
            }
        }
        Self::unlink_resolved_alarms(&tx, &failures).await?;
        tx.commit().await?;
        Ok(CheckInIngestResult {
            accepted: items.len() as u64,
            pending_configuration: pending.values().sum(),
        })

        }.await.map_err(|error: CronMonitorError| error.with_context("ingest_report_at", Some(project), None))
    }
    async fn configure_monitor(
        tx: &DatabaseTransaction,
        monitor: &mut CronMonitor,
        config: &MonitorConfig,
        now: DateTime<Utc>,
    ) -> Result<(), CronMonitorError> {
        monitor.config = config.stored_json()?;
        let raised = config.severity > monitor.configured_severity();
        monitor.alarm_severity = Some(config.severity.as_str().into());
        monitor.next_expected_at = config.next_after(now)?;
        // Failures that arrived before the configuration fail the monitor now,
        // at the severity it is configured with here.
        tx.execute(sql("UPDATE cron_monitors SET config=$2,alarm_severity=$6,pending_alarm_severity=CASE WHEN status='unconfigured' AND consecutive_failures >= $4 THEN $6 ELSE pending_alarm_severity END,next_expected_at=$3,alarm_pending=alarm_pending OR status='unconfigured',status=CASE WHEN status='unconfigured' THEN CASE WHEN consecutive_failures >= $4 THEN 'failing' WHEN consecutive_successes >= $5 THEN 'ok' ELSE 'unknown' END ELSE status END WHERE id=$1",vec![monitor.id.into(),monitor.config.clone().into(),monitor.next_expected_at.into(),(config.failure_issue_threshold as i32).into(),(config.recovery_threshold as i32).into(),config.severity.as_str().into()])).await?;
        if let Some(alarm) = monitor.alarm_id.filter(|_| raised) {
            Self::raise_open_alarm(tx, monitor.project_id, alarm, config.severity).await?;
        }
        Ok(())
    }
    /// Raise the monitor's open alarm to a `severity` configured since, and
    /// announce it again at that severity. A lower one applies from the next
    /// failure.
    async fn raise_open_alarm(
        tx: &DatabaseTransaction,
        project: i32,
        alarm: i32,
        severity: MonitorSeverity,
    ) -> Result<(), CronMonitorError> {
        crate::AlarmService::raise_severity_in(tx, alarm, project, severity.into()).await?;
        Ok(())
    }
    async fn initialize_deadlines(
        tx: &DatabaseTransaction,
        monitor: i32,
        config: &MonitorConfig,
    ) -> Result<(), DbErr> {
        tx.execute(sql("UPDATE cron_monitor_runs SET deadline_at=started_at+$2::int * INTERVAL '1 minute' WHERE id IN (SELECT id FROM cron_monitor_runs WHERE monitor_id=$1 AND status='in_progress' AND deadline_at IS NULL ORDER BY id LIMIT 100)",vec![monitor.into(),(config.max_runtime as i32).into()])).await?;
        Ok(())
    }
    async fn reserve_run_slot(
        tx: &DatabaseTransaction,
        monitor: i32,
    ) -> Result<(), CronMonitorError> {
        let count = tx
            .query_one(sql(
                "SELECT count(*) AS n FROM cron_monitor_runs WHERE monitor_id=$1",
                vec![monitor.into()],
            ))
            .await?
            .ok_or_else(|| DbErr::Custom("run count missing".into()))?
            .try_get::<i64>("", "n")?;
        if count >= 10000 {
            let removed=tx.execute(sql("DELETE FROM cron_monitor_runs WHERE id IN (SELECT id FROM cron_monitor_runs WHERE monitor_id=$1 AND finished_at IS NOT NULL ORDER BY id LIMIT 100)",vec![monitor.into()])).await?.rows_affected();
            if removed == 0 {
                return Err(CronMonitorError::Limit);
            }
        }
        Ok(())
    }
    /// Record the outcome of `count` runs, and in `failures` that a run of
    /// `id` failed: the transaction must then end with
    /// [`Self::unlink_resolved_alarms`].
    async fn record_result(
        tx: &DatabaseTransaction,
        id: i32,
        ok: bool,
        config: &MonitorConfig,
        count: i32,
        failures: &mut RecordedFailures,
    ) -> Result<(), DbErr> {
        // A failure that leaves the monitor failing records the severity it
        // failed at, so a severity changed before the sweep raises its alarm
        // applies from the next failure. One already waiting is kept, and a
        // recovery clears it.
        let recorded = tx.query_one(sql("UPDATE cron_monitors SET alarm_pending=true, pending_alarm_severity=CASE WHEN NOT $2 AND (status='failing' OR consecutive_failures+$5 >= $3) THEN COALESCE(pending_alarm_severity,$6) WHEN $2 AND consecutive_successes+1 >= $4 THEN NULL ELSE pending_alarm_severity END, consecutive_failures=CASE WHEN $2 THEN 0 ELSE LEAST(consecutive_failures+$5,1000000) END, consecutive_successes=CASE WHEN $2 THEN LEAST(consecutive_successes+1,1000000) ELSE 0 END,status=CASE WHEN $2 AND consecutive_successes+1 >= $4 THEN 'ok' WHEN NOT $2 AND consecutive_failures+$5 >= $3 THEN 'failing' ELSE status END WHERE id=$1 AND enabled RETURNING status,pending_alarm_severity IS NULL AS nothing_waiting",vec![id.into(),ok.into(),(config.failure_issue_threshold as i32).into(),(config.recovery_threshold as i32).into(),count.into(),config.severity.as_str().into()])).await?;
        // A disabled monitor records nothing, so no row comes back.
        let (failing, nothing_waiting) = match &recorded {
            Some(row) => (
                row.try_get::<String>("", "status")? == "failing",
                row.try_get::<bool>("", "nothing_waiting")?,
            ),
            None => (false, false),
        };
        if !ok {
            let first = failures.entry(id).or_insert(None);
            if failing {
                first.get_or_insert(config.severity);
            }
        } else if nothing_waiting {
            // A recovery settled the failures before it: the next one that
            // fails the monitor decides the severity, not one of those.
            if let Some(first) = failures.get_mut(&id) {
                *first = None;
            }
        }
        Ok(())
    }
    /// Drop the link of every monitor in `failures` to an alarm that is
    /// resolved by now. The last step before the commit that makes those
    /// failures visible.
    ///
    /// The sweep takes a resolved alarm that is still linked as resolved by
    /// someone who could see every failure recorded, and raises nothing for
    /// them. So the links are checked here rather than as each run is
    /// recorded, when the rest of the batch still kept the failure invisible,
    /// and the alarms stay locked until the commit: a resolution either
    /// committed before this and is unlinked, or waits and then covers a
    /// failure anyone can see. The run's own times cannot tell: they are from
    /// when the check-in arrived, before it waited for its locks.
    ///
    /// A resolution also settled any failure still waiting, so the monitor is
    /// raised at the severity of the first failure recorded here since it
    /// last recovered. With none, what waits is from this transaction too
    /// (a configuration that failed the monitor) and is kept.
    async fn unlink_resolved_alarms(
        tx: &DatabaseTransaction,
        failures: &RecordedFailures,
    ) -> Result<(), DbErr> {
        if failures.is_empty() {
            return Ok(());
        }
        let ids = failures
            .keys()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        // One statement, in ID order, so nothing else is waited for while
        // these locks are held.
        let linked = tx
            .query_all(sql(
                &format!("SELECT m.id AS monitor_id,a.status FROM cron_monitors m JOIN alarms a ON a.id=m.alarm_id WHERE m.id IN ({ids}) ORDER BY a.id FOR SHARE OF a"),
                vec![],
            ))
            .await?;
        for row in linked {
            if row.try_get::<String>("", "status")? != "resolved" {
                continue;
            }
            let id: i32 = row.try_get("", "monitor_id")?;
            let severity = failures.get(&id).copied().flatten();
            tx.execute(sql("UPDATE cron_monitors SET alarm_id=NULL,pending_alarm_severity=CASE WHEN status='failing' AND $2::text IS NOT NULL THEN $2 ELSE pending_alarm_severity END WHERE id=$1 AND enabled",vec![id.into(),severity.map(MonitorSeverity::as_str).into()])).await?;
        }
        Ok(())
    }
    async fn reschedule(
        tx: &DatabaseTransaction,
        id: i32,
        config: &MonitorConfig,
    ) -> Result<(), DbErr> {
        tx.execute(sql("UPDATE cron_monitors SET next_check_at=LEAST(next_expected_at + $2::int * INTERVAL '1 minute',(SELECT min(COALESCE(deadline_at,started_at)) FROM cron_monitor_runs WHERE monitor_id=$1 AND status='in_progress')) WHERE id=$1",vec![id.into(),(config.checkin_margin as i32).into()])).await?;
        Ok(())
    }
    /// Log that `monitor`'s stored configuration cannot be evaluated and look
    /// at it again in [`UNEVALUABLE_MONITOR_RETRY_MINUTES`]. Its stored
    /// configuration is not touched; it is evaluated again once its schedule
    /// is updated, from the console or the API, or by a check-in carrying a
    /// new schedule for a monitor its SDK configures.
    ///
    /// `runs_timed_out` says whether this tick timed out the monitor's
    /// started runs. Only then does an earlier started run's deadline bring
    /// the next look forward, so the remaining runs time out on time; every
    /// deadline still in the past then belongs to a run beyond this tick's
    /// bounded page, which the next tick times out. A configuration that does
    /// not decode cannot time out its runs (their failure needs its
    /// thresholds), so its overdue deadlines would make it due on every tick,
    /// logging each time and, with enough such monitors, taking every batch
    /// slot from the healthy ones: it waits the full interval instead.
    async fn defer_unevaluable(
        tx: &DatabaseTransaction,
        monitor: &CronMonitor,
        error: &CronMonitorError,
        runs_timed_out: bool,
        now: DateTime<Utc>,
    ) -> Result<(), CronMonitorError> {
        tracing::warn!(
            monitor_id = monitor.id,
            project_id = monitor.project_id,
            error = %error,
            retry_in_minutes = UNEVALUABLE_MONITOR_RETRY_MINUTES,
            runs_timed_out,
            "cron monitor's stored configuration cannot be evaluated; its missed starts are not \
             detected until it is updated"
        );
        tx.execute(sql(
            "UPDATE cron_monitors SET next_check_at=CASE WHEN $3 THEN LEAST($2,(SELECT min(COALESCE(deadline_at,started_at)) FROM cron_monitor_runs WHERE monitor_id=$1 AND status='in_progress')) ELSE $2 END WHERE id=$1",
            vec![
                monitor.id.into(),
                (now + Duration::minutes(UNEVALUABLE_MONITOR_RETRY_MINUTES)).into(),
                runs_timed_out.into(),
            ],
        ))
        .await?;
        Ok(())
    }
    /// Time out the monitor's started runs whose deadline passed, then, when
    /// its next start was due and is not here, record a missed run and move
    /// the expected start to `next`, the schedule's next occurrence after
    /// `now`. Timing out needs no schedule; recording a missed start does,
    /// so with `next` of `None` (a stored schedule this build cannot
    /// evaluate) the runs are still timed out and only that part is skipped.
    async fn evaluate_deadlines(
        tx: &DatabaseTransaction,
        monitor: &CronMonitor,
        config: &MonitorConfig,
        next: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
        failures: &mut RecordedFailures,
    ) -> Result<(), CronMonitorError> {
        let timed_out=tx.execute(sql("UPDATE cron_monitor_runs SET status='timeout',finished_at=$2,deadline_at=NULL WHERE id IN (SELECT id FROM cron_monitor_runs WHERE monitor_id=$1 AND status='in_progress' AND deadline_at <= $2 ORDER BY deadline_at LIMIT 100)",vec![monitor.id.into(),now.into()])).await?.rows_affected();
        if timed_out > 0 {
            let count = timed_out.min(1000000) as i32;
            Self::record_result(tx, monitor.id, false, config, count, failures).await?;
        }
        let Some(next) = next else {
            return Ok(());
        };
        if monitor.next_expected_at + Duration::minutes(i64::from(config.checkin_margin)) <= now {
            Self::reserve_run_slot(tx, monitor.id).await?;
            let missed_id = format!("missed:{}", monitor.next_expected_at.timestamp());
            tx.execute(sql("INSERT INTO cron_monitor_runs(monitor_id,check_in_id,status,started_at,finished_at) VALUES($1,$2,'missed',$3,$4) ON CONFLICT DO NOTHING",vec![monitor.id.into(),missed_id.into(),monitor.next_expected_at.into(),now.into()])).await?;
            Self::record_result(tx, monitor.id, false, config, 1, failures).await?;
            tx.execute(sql(
                "UPDATE cron_monitors SET next_expected_at=$2 WHERE id=$1",
                vec![monitor.id.into(), next.into()],
            ))
            .await?;
        }
        Ok(())
    }
    /// Indexed, bounded work. Multiple instances claim disjoint due rows.
    /// A monitor whose stored schedule cannot be evaluated is skipped, with a
    /// warning, without failing the rest of its batch.
    /// Downtime coalesces missed occurrences into one failure per monitor;
    /// it never creates an unbounded historical backlog after a restart.
    pub async fn detect_due(&self, now: DateTime<Utc>) -> Result<usize, CronMonitorError> {
        async {
        let tx = self.db.begin().await?;
        let due=CronMonitor::find_by_statement(sql("SELECT * FROM cron_monitors WHERE enabled AND next_check_at <= $1 ORDER BY next_check_at LIMIT 100 FOR UPDATE SKIP LOCKED",vec![now.into()])).all(&tx).await?;
        let mut failures = RecordedFailures::new();
        for monitor in &due {
            if !Self::scope_is_live(&tx, monitor.project_id, monitor.environment_id).await? {
                // Park deleted scopes out of the due index. A future valid
                // check-in after restoration reschedules the monitor normally.
                tx.execute(sql("UPDATE cron_monitors SET next_check_at='9999-12-31 00:00:00+00',alarm_pending=false,pending_alarm_severity=NULL WHERE id=$1",vec![monitor.id.into()])).await?;
                continue;
            }
            // A stored configuration this build cannot read skips this
            // monitor only: failing here would roll back missed-run detection
            // for every other monitor in the batch. It is left as stored and
            // looked at again an hour later, even with overdue started runs,
            // so it does not hold a batch slot every tick.
            let config = match monitor.stored_config() {
                Ok(Some(config)) => config,
                Ok(None) | Err(_) => {
                    let error = CronMonitorError::StoredConfiguration {
                        monitor_id: monitor.id,
                    };
                    Self::defer_unevaluable(&tx, monitor, &error, false, now).await?;
                    continue;
                }
            };
            Self::initialize_deadlines(&tx, monitor.id, &config).await.map_err(|error| CronMonitorError::from(error).with_context("evaluate cron deadlines", Some(monitor.project_id), Some(monitor.id)))?;
            // A schedule an earlier cron parser accepted (such as
            // `5, * * * *`) may no longer parse. Started runs are still timed
            // out, since that needs no schedule; only recording a missed start
            // is skipped, until the schedule is updated.
            let next = config.next_after(now);
            Self::evaluate_deadlines(&tx, monitor, &config, next.as_ref().ok().copied(), now, &mut failures).await.map_err(|error| error.with_context("evaluate cron deadlines", Some(monitor.project_id), Some(monitor.id)))?;
            match next {
                Ok(_) => Self::reschedule(&tx, monitor.id, &config).await.map_err(|error| CronMonitorError::from(error).with_context("evaluate cron deadlines", Some(monitor.project_id), Some(monitor.id)))?,
                Err(error) => Self::defer_unevaluable(&tx, monitor, &error, true, now).await?,
            }
        }
        Self::unlink_resolved_alarms(&tx, &failures).await?;
        tx.commit().await?;
        // Retention holds no monitor locks, so pruning another monitor's rows
        // cannot deadlock a multi-monitor check-in batch. At most 1000 per tick.
        self.db.execute(sql("DELETE FROM cron_monitor_runs WHERE id IN (SELECT id FROM cron_monitor_runs WHERE finished_at < $1 ORDER BY finished_at LIMIT 1000)",vec![(now-Duration::days(30)).into()])).await?;
        Ok(due.len())

        }.await.map_err(|error: CronMonitorError| error.with_context("detect_due", None, None))
    }
    pub async fn list(
        &self,
        project: i32,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<CronMonitor>, CronMonitorError> {
        async {
            Ok(CronMonitor::find_by_statement(sql(
                "SELECT * FROM cron_monitors WHERE project_id=$1 ORDER BY id LIMIT $2 OFFSET $3",
                vec![
                    project.into(),
                    (limit.clamp(1, 100) as i64).into(),
                    (offset.min(i64::MAX as u64) as i64).into(),
                ],
            ))
            .all(self.db.as_ref())
            .await?)
        }
        .await
        .map_err(|error: CronMonitorError| error.with_context("list", Some(project), None))
    }
    pub async fn runs(
        &self,
        project: i32,
        monitor: i32,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<CronMonitorRun>, CronMonitorError> {
        async {
        Ok(CronMonitorRun::find_by_statement(sql("SELECT r.* FROM cron_monitor_runs r JOIN cron_monitors m ON m.id=r.monitor_id WHERE m.project_id=$1 AND m.id=$2 ORDER BY r.id DESC LIMIT $3 OFFSET $4",vec![project.into(),monitor.into(),(limit.clamp(1,100) as i64).into(),(offset.min(i64::MAX as u64) as i64).into()])).all(self.db.as_ref()).await?)

        }.await.map_err(|error: CronMonitorError| error.with_context("runs", Some(project), Some(monitor)))
    }
    /// Durable pending flags retry alarm publication after process/storage failures.
    /// Native alarms expose failures in the existing console and notification routes.
    pub async fn sync_alarms(&self, alarms: &crate::AlarmService) -> Result<(), CronMonitorError> {
        let sync = async {
            let tx = self.db.begin().await?;
            // Everything a monitor's alarm depends on is read with the batch, so
            // its locks are not held for further reads of each monitor.
            let pending = tx.query_all(sql(&format!("SELECT m.*,a.id AS active_alarm_id,({}) AS scope_live,EXISTS(SELECT 1 FROM alarms r WHERE r.id=m.alarm_id AND r.status='resolved') AS alarm_resolved FROM cron_monitors m LEFT JOIN alarms a ON a.id=m.alarm_id AND a.project_id=m.project_id AND a.alarm_type='cron_job_failed' AND a.status IN ('firing','acknowledged') AND a.metadata->>'cron_monitor_id'=m.id::text WHERE m.alarm_pending ORDER BY m.id LIMIT 100 FOR UPDATE OF m SKIP LOCKED",live_scope("m.project_id","m.environment_id")),vec![])).await?;
            let mut changes = Vec::new();
            let mut first_error = None;
            for row in pending {
                let monitor = CronMonitor::from_query_result(&row, "")?;
                let (project_id, monitor_id) = (monitor.project_id, monitor.id);
                // One monitor's error leaves it for the next sweep, and does
                // not undo what was done for the others.
                let savepoint = tx.begin().await?;
                match self.sync_alarm(&savepoint, alarms, &row, monitor).await {
                    Ok(change) => {
                        savepoint.commit().await?;
                        changes.extend(change);
                    }
                    Err(error) => {
                        savepoint.rollback().await?;
                        let error = error.with_context(
                            "synchronize monitor alarm",
                            Some(project_id),
                            Some(monitor_id),
                        );
                        tracing::error!(project_id, monitor_id, %error, "Failed to synchronize a cron monitor's alarm");
                        first_error.get_or_insert(error);
                    }
                }
            }
            tx.commit().await?;
            // Nobody is told of a change before it is stored, and no lock is
            // held while they are.
            alarms.announce_committed(changes).await;
            first_error.map_or(Ok(()), Err)
        };
        sync.await
            .map_err(|error: CronMonitorError| error.with_context("sync_alarms", None, None))
    }
    /// Raise or resolve the alarm of one monitor of the batch and link it, in
    /// the caller's transaction. Returns what to announce once it committed.
    async fn sync_alarm(
        &self,
        tx: &DatabaseTransaction,
        alarms: &crate::AlarmService,
        row: &sea_orm::QueryResult,
        monitor: CronMonitor,
    ) -> Result<Option<crate::CommittedChange>, CronMonitorError> {
        let mut change = None;
        // The bounded batch joins active alarms. A manually resolved
        // historical link cannot suppress the next failing run.
        let mut alarm_id: Option<i32> = row.try_get("", "active_alarm_id")?;
        // A failure an operator resolved, or whose project or environment
        // is deleted: it raises nothing until a later run fails.
        let mut settled = false;
        // The severity the failure was recorded at; the configured one
        // for a failure recorded before it was kept, or by an older build.
        let recorded: Option<String> = row.try_get("", "pending_alarm_severity")?;
        let severity = match recorded.as_deref() {
            Some(stored) => MonitorSeverity::recorded(stored).unwrap_or_else(|| {
                tracing::warn!(
                    project_id = monitor.project_id,
                    monitor_id = monitor.id,
                    severity = stored,
                    "Unknown recorded cron failure severity; raising at the configured one"
                );
                monitor.configured_severity()
            }),
            None => monitor.configured_severity(),
        };
        if monitor.enabled && monitor.status == "failing" {
            if alarm_id.is_none() {
                // Recover the link if the process stopped after AlarmService
                // committed but before this transaction committed its pointer.
                alarm_id=tx.query_one(sql("SELECT id FROM alarms WHERE project_id=$1 AND alarm_type='cron_job_failed' AND status IN ('firing','acknowledged') AND metadata->>'cron_monitor_id'=$2 ORDER BY id DESC LIMIT 1",vec![monitor.project_id.into(),monitor.id.to_string().into()])).await?.map(|r|r.try_get("","id")).transpose()?;
            }
            // An open alarm keeps its severity here. Configuring a higher
            // one raises it (`raise_open_alarm`).
            if alarm_id.is_none() {
                // Recording a failure unlinks an alarm that was already
                // resolved (`unlink_resolved_alarms`): one still linked
                // was resolved knowing of this failure.
                settled = !row.try_get::<bool>("", "scope_live")?
                    || row.try_get::<bool>("", "alarm_resolved")?;
                if settled {
                    alarm_id = monitor.alarm_id;
                } else {
                    let recent = self.runs(monitor.project_id, monitor.id, 1, 0).await?;
                    change=alarms.fire_alarm_in(tx, &crate::FireAlarmRequest {
                            project_id:Some(monitor.project_id),environment_id:monitor.environment_id,
                            deployment_id:None,container_id:None,service_id:None,
                            alarm_type:crate::AlarmType::CronJobFailed,severity:severity.into(),
                            title:format!("Cron monitor {} is failing", monitor.slug),
                            message:format!("Latest run: {}. Consecutive failures: {}; consecutive successes: {}. Recovery requires {} successful runs.",recent.first().map(|run|run.status.as_str()).unwrap_or("unknown"),monitor.consecutive_failures,monitor.consecutive_successes,monitor.config["recovery_threshold"]),
                            metadata:Some(serde_json::json!({"cron_monitor_id":monitor.id,"monitor_slug":monitor.slug,"config":monitor.config,"latest_run":recent.first(),"consecutive_failures":monitor.consecutive_failures})),
                        }).await.map_err(|source| CronMonitorError::from(source).with_context("raise cron failure alarm", Some(monitor.project_id), Some(monitor.id)))?;
                    alarm_id = change.as_ref().map(crate::CommittedChange::alarm_id);
                }
            }
        } else if monitor.status == "ok" || monitor.status == "unknown" || !monitor.enabled {
            if let Some(id) = alarm_id {
                change = alarms
                    .resolve_alarm_in(tx, id, Some(monitor.project_id))
                    .await
                    .map_err(|source| {
                        CronMonitorError::from(source).with_context(
                            "resolve cron failure alarm",
                            Some(monitor.project_id),
                            Some(monitor.id),
                        )
                    })?;
            }
            alarm_id = None;
        }
        let retry =
            monitor.enabled && monitor.status == "failing" && alarm_id.is_none() && !settled;
        tx.execute(sql(
                "UPDATE cron_monitors SET alarm_id=$2,alarm_pending=$3,pending_alarm_severity=CASE WHEN $3 THEN pending_alarm_severity END WHERE id=$1",
                vec![monitor.id.into(), alarm_id.into(), retry.into()],
            ))
            .await?;
        Ok(change)
    }
    pub fn start(self: &Arc<Self>, alarms: Arc<crate::AlarmService>) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Err(error) = service.detect_due(Utc::now()).await {
                    tracing::error!(error = %error, "Cron monitor deadline detection failed");
                }
                if let Err(error) = service.sync_alarms(&alarms).await {
                    tracing::error!(error = %error, "Cron monitor alarm synchronization failed");
                }
            }
        });
    }
}

#[cfg(test)]
mod alarm_tests;
#[cfg(test)]
mod tests;
