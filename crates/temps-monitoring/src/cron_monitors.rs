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
// Declared from least to most severe: the derived order says which change escalates.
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
    // Stored configs omit the default, so servers that predate the field can still read them.
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    /// The severity a stored config asks for; `warning` when it names none
    /// or one this server cannot read, so an alarm is never blocked by it.
    fn configured(config: &serde_json::Value) -> Self {
        config
            .get("severity")
            .and_then(|value| Self::deserialize(value).ok())
            .unwrap_or_default()
    }
    /// The severity an alarm row stores, `None` for one this server cannot read.
    fn of_alarm(severity: &str) -> Option<Self> {
        Self::deserialize(serde_json::Value::from(severity)).ok()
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
                monitor=CronMonitor::find_by_statement(sql("INSERT INTO cron_monitors(project_id,environment_id,slug,config,next_expected_at,next_check_at,last_check_in_at,status) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING *",vec![project.into(),environment.into(),item.slug.clone().into(),serde_json::to_value(item.config.as_ref()).map_err(|_|CronMonitorError::Invalid { reason: "configuration".into() })?.into(),next.into(),due.into(),now.into(),(if item.config.is_some(){"unknown"}else{"unconfigured"}).into()])).one(&tx).await?;
            }
            let mut monitor =
                monitor.ok_or_else(|| DbErr::Custom("monitor missing after insert".into()))?;
            let mut config: Option<MonitorConfig> = if monitor.config.is_null() {
                None
            } else {
                match serde_json::from_value(monitor.config.clone()) {
                    Ok(config) => Some(config),
                    // The SDK configures this monitor: a check-in carrying a
                    // valid configuration replaces one that does not decode,
                    // through the configure branch below. Without one, or for
                    // a monitor configured in Temps, the stored one is an error.
                    Err(_) if !monitor.managed_config && item.config.is_some() => None,
                    Err(_) => {
                        return Err(CronMonitorError::StoredConfiguration {
                            monitor_id: monitor.id,
                        });
                    }
                }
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
                    Self::evaluate_deadlines(&tx, &monitor, config, next, now).await?;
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
                    Self::record_result(&tx, monitor.id, false, configured, 1).await?;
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
                    Self::record_result(&tx, monitor.id, item.status == "ok", config, 1).await?;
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
        // A failing monitor's open alarm carries the configured severity, and
        // only a pending row is synchronized: queue it when the severity
        // changes, even on a start check-in that records no result.
        let severity_changed = MonitorSeverity::configured(&monitor.config) != config.severity;
        monitor.config = serde_json::to_value(config).map_err(|_| CronMonitorError::Invalid {
            reason: "configuration".into(),
        })?;
        monitor.next_expected_at = config.next_after(now)?;
        tx.execute(sql("UPDATE cron_monitors SET config=$2,next_expected_at=$3,alarm_pending=alarm_pending OR status='unconfigured' OR ($6 AND status='failing'),status=CASE WHEN status='unconfigured' THEN CASE WHEN consecutive_failures >= $4 THEN 'failing' WHEN consecutive_successes >= $5 THEN 'ok' ELSE 'unknown' END ELSE status END WHERE id=$1",vec![monitor.id.into(),monitor.config.clone().into(),monitor.next_expected_at.into(),(config.failure_issue_threshold as i32).into(),(config.recovery_threshold as i32).into(),severity_changed.into()])).await?;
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
    async fn record_result(
        tx: &DatabaseTransaction,
        id: i32,
        ok: bool,
        config: &MonitorConfig,
        count: i32,
    ) -> Result<(), DbErr> {
        tx.execute(sql("UPDATE cron_monitors SET alarm_pending=true, consecutive_failures=CASE WHEN $2 THEN 0 ELSE LEAST(consecutive_failures+$5,1000000) END, consecutive_successes=CASE WHEN $2 THEN LEAST(consecutive_successes+1,1000000) ELSE 0 END,status=CASE WHEN $2 AND consecutive_successes+1 >= $4 THEN 'ok' WHEN NOT $2 AND consecutive_failures+$5 >= $3 THEN 'failing' ELSE status END WHERE id=$1 AND enabled",vec![id.into(),ok.into(),(config.failure_issue_threshold as i32).into(),(config.recovery_threshold as i32).into(),count.into()])).await?;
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
    ) -> Result<(), CronMonitorError> {
        let timed_out=tx.execute(sql("UPDATE cron_monitor_runs SET status='timeout',finished_at=$2,deadline_at=NULL WHERE id IN (SELECT id FROM cron_monitor_runs WHERE monitor_id=$1 AND status='in_progress' AND deadline_at <= $2 ORDER BY deadline_at LIMIT 100)",vec![monitor.id.into(),now.into()])).await?.rows_affected();
        if timed_out > 0 {
            Self::record_result(tx, monitor.id, false, config, timed_out.min(1000000) as i32)
                .await?;
        }
        let Some(next) = next else {
            return Ok(());
        };
        if monitor.next_expected_at + Duration::minutes(i64::from(config.checkin_margin)) <= now {
            Self::reserve_run_slot(tx, monitor.id).await?;
            let missed_id = format!("missed:{}", monitor.next_expected_at.timestamp());
            tx.execute(sql("INSERT INTO cron_monitor_runs(monitor_id,check_in_id,status,started_at,finished_at) VALUES($1,$2,'missed',$3,$4) ON CONFLICT DO NOTHING",vec![monitor.id.into(),missed_id.into(),monitor.next_expected_at.into(),now.into()])).await?;
            Self::record_result(tx, monitor.id, false, config, 1).await?;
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
        for monitor in &due {
            let live=tx.query_one(sql("SELECT id FROM projects WHERE id=$1 AND is_deleted=FALSE AND deleted_at IS NULL AND ($2::int IS NULL OR EXISTS(SELECT 1 FROM environments WHERE id=$2 AND project_id=$1 AND deleted_at IS NULL))",vec![monitor.project_id.into(),monitor.environment_id.into()])).await?;
            if live.is_none() {
                // Park deleted scopes out of the due index. A future valid
                // check-in after restoration reschedules the monitor normally.
                tx.execute(sql("UPDATE cron_monitors SET next_check_at='9999-12-31 00:00:00+00',alarm_pending=false WHERE id=$1",vec![monitor.id.into()])).await?;
                continue;
            }
            // A stored configuration this build cannot read skips this
            // monitor only: failing here would roll back missed-run detection
            // for every other monitor in the batch. It is left as stored and
            // looked at again an hour later, even with overdue started runs,
            // so it does not hold a batch slot every tick.
            let config = match serde_json::from_value::<MonitorConfig>(monitor.config.clone()) {
                Ok(config) => config,
                Err(_) => {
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
            Self::evaluate_deadlines(&tx, monitor, &config, next.as_ref().ok().copied(), now).await.map_err(|error| error.with_context("evaluate cron deadlines", Some(monitor.project_id), Some(monitor.id)))?;
            match next {
                Ok(_) => Self::reschedule(&tx, monitor.id, &config).await.map_err(|error| CronMonitorError::from(error).with_context("evaluate cron deadlines", Some(monitor.project_id), Some(monitor.id)))?,
                Err(error) => Self::defer_unevaluable(&tx, monitor, &error, true, now).await?,
            }
        }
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
    ///
    /// Alarm state is committed first; notifications are sent after, with no
    /// transaction open. Whatever a failure or a restart leaves unsent is
    /// still recorded as owed (a pending monitor for a recovery, the alarm's
    /// [`crate::ANNOUNCEMENT_DUE`] for a page), so the next sweep sends it.
    pub async fn sync_alarms(&self, alarms: &crate::AlarmService) -> Result<(), CronMonitorError> {
        async {
            let settled = self.settle_alarms(alarms).await;
            let mut result = Ok(());
            for (monitor_id, project_id, alarm_id) in settled.as_deref().unwrap_or_default() {
                // Recovers at every destination that accepted its failure.
                if let Err(source) = alarms.resolve_alarm(*alarm_id, Some(*project_id)).await {
                    let error = CronMonitorError::from(source).with_context("resolve cron failure alarm", Some(*project_id), Some(*monitor_id));
                    tracing::error!(%error, alarm_id, monitor_id, "Cron failure alarm not resolved; the next sweep retries it");
                    result = Err(error);
                }
            }
            self.announce_owed(alarms).await?;
            settled?;
            result
        }.await.map_err(|error: CronMonitorError| error.with_context("sync_alarms", None, None))
    }
    /// Bring the alarms of pending monitors in line with their status:
    /// failing ones have an open alarm at their severity, owing its
    /// notification when new or raised. Returns the open alarms of recovered
    /// ones as (monitor, project, alarm); those monitors stay pending until a
    /// sweep finds the alarm closed.
    async fn settle_alarms(
        &self,
        alarms: &crate::AlarmService,
    ) -> Result<Vec<(i32, i32, i32)>, CronMonitorError> {
        let tx = self.db.begin().await?;
        let mut recovered_alarms = Vec::new();
        let pending=tx.query_all(sql("SELECT m.*,a.id AS active_alarm_id,a.severity AS active_alarm_severity FROM cron_monitors m LEFT JOIN alarms a ON a.id=m.alarm_id AND a.project_id=m.project_id AND a.alarm_type='cron_job_failed' AND a.status IN ('firing','acknowledged') AND a.metadata->>'cron_monitor_id'=m.id::text WHERE m.alarm_pending ORDER BY m.id LIMIT 100 FOR UPDATE OF m SKIP LOCKED",vec![])).await?;
        for row in pending {
            let monitor = CronMonitor::from_query_result(&row, "")?;
            let project_id = monitor.project_id;
            let monitor_id = monitor.id;
            async {
            // The bounded batch joins active alarms. A manually resolved
            // historical link cannot suppress the next failing run.
            let mut alarm_id: Option<i32> = row.try_get("", "active_alarm_id")?;
            let mut active_severity: Option<String> = row.try_get("", "active_alarm_severity")?;
            if monitor.enabled && monitor.status == "failing" {
                let configured = MonitorSeverity::configured(&monitor.config);
                let severity: crate::AlarmSeverity = configured.into();
                if alarm_id.is_none() {
                    // Recover the link if the process stopped after AlarmService
                    // committed but before this transaction committed its pointer.
                    let recovered=tx.query_one(sql("SELECT id,severity FROM alarms WHERE project_id=$1 AND alarm_type='cron_job_failed' AND status IN ('firing','acknowledged') AND metadata->>'cron_monitor_id'=$2 ORDER BY id DESC LIMIT 1",vec![monitor.project_id.into(),monitor.id.to_string().into()])).await?;
                    if let Some(recovered) = recovered {
                        alarm_id = Some(recovered.try_get("", "id")?);
                        active_severity = Some(recovered.try_get("", "severity")?);
                    }
                }
                if alarm_id.is_none() {
                    let request = self.failure_alarm_request(&monitor, severity).await?;
                    alarm_id=alarms.fire_alarm_unannounced(request).await.map_err(|source| CronMonitorError::from(source).with_context("raise cron failure alarm", Some(monitor.project_id), Some(monitor.id)))?;
                } else if let (Some(id), Some(active)) = (alarm_id, active_severity.as_deref()) {
                    // An SDK check-in rewrites an unmanaged monitor's config
                    // without resetting it, so its open alarm outlives a
                    // severity change. A raised severity is carried onto the
                    // open alarm and announced, since routes that match only
                    // the new severity never heard of this failure. A lowered
                    // one waits for the next alarm: the routes that heard of
                    // this failure must still hear of its recovery.
                    let raised = MonitorSeverity::of_alarm(active)
                        .is_none_or(|previous| configured > previous);
                    if raised && active != severity.as_str() {
                        // Guarded by the severity read, so a concurrent change
                        // is not announced twice. An alarm that predates the
                        // announced list starts it with every destination of
                        // its old severity. A silenced alarm takes the new
                        // severity but owes no announcement at it: the
                        // operator muted this failure, and routes that never
                        // heard of it must not hear of its recovery either.
                        let changed=tx.query_one(sql(&format!("UPDATE alarms SET severity=$3,metadata=jsonb_set(COALESCE(metadata,'{{}}'::jsonb)-'{due}','{{{key}}}',COALESCE(metadata->'{key}',jsonb_build_array('{prefix}'||severity)))||CASE WHEN silenced_until>now() THEN '{{}}'::jsonb ELSE jsonb_build_object('{due}','{{}}'::jsonb) END,updated_at=now() WHERE id=$1 AND project_id=$2 AND alarm_type='cron_job_failed' AND status IN ('firing','acknowledged') AND severity=$4 RETURNING COALESCE(silenced_until>now(),false) AS silenced",key=crate::ANNOUNCED_DESTINATIONS,due=crate::ANNOUNCEMENT_DUE,prefix=temps_core::notifications::SEVERITY_DESTINATION),vec![id.into(),monitor.project_id.into(),severity.as_str().into(),active.into()])).await?;
                        if let Some(row) = changed {
                            let silenced: bool = row.try_get("", "silenced")?;
                            tracing::info!(alarm_id = id, project_id = monitor.project_id, monitor_id = monitor.id, severity = severity.as_str(), silenced, "Cron failure alarm raised; announced unless silenced");
                        }
                    }
                }
            } else if monitor.status == "ok" || monitor.status == "unknown" || !monitor.enabled {
                if let Some(id) = alarm_id {
                    recovered_alarms.push((monitor.id, monitor.project_id, id));
                    return Ok(());
                }
            }
            let retry = monitor.enabled && monitor.status == "failing" && alarm_id.is_none();
            tx.execute(sql(
                "UPDATE cron_monitors SET alarm_id=$2,alarm_pending=$3 WHERE id=$1",
                vec![monitor.id.into(), alarm_id.into(), retry.into()],
            ))
            .await?;
                Ok::<(), CronMonitorError>(())
            }.await.map_err(|error| error.with_context("synchronize monitor alarm", Some(project_id), Some(monitor_id)))?;
        }
        tx.commit().await?;
        Ok(recovered_alarms)
    }
    /// Send the failure notifications open alarms of failing monitors owe
    /// and are due: never tried first, then the longest due, so ones nobody
    /// accepts cannot starve the rest. At most 100 per sweep.
    async fn announce_owed(&self, alarms: &crate::AlarmService) -> Result<(), CronMonitorError> {
        let due = crate::ANNOUNCEMENT_DUE;
        let owed=self.db.query_all(sql(&format!("SELECT m.*,a.id AS due_alarm_id,a.severity AS due_severity FROM cron_monitors m JOIN alarms a ON a.id=m.alarm_id AND a.project_id=m.project_id WHERE m.enabled AND m.status='failing' AND a.alarm_type='cron_job_failed' AND a.status IN ('firing','acknowledged') AND a.metadata->'{due}' IS NOT NULL AND COALESCE((a.metadata->'{due}'->>'retry_at')::timestamptz<=now(),true) ORDER BY (a.metadata->'{due}'->>'retry_at')::timestamptz NULLS FIRST,a.id LIMIT 100"),vec![])).await?;
        for row in owed {
            let monitor = CronMonitor::from_query_result(&row, "")?;
            let alarm_id: i32 = row.try_get("", "due_alarm_id")?;
            let severity: String = row.try_get("", "due_severity")?;
            let severity = crate::AlarmSeverity::parse(&severity)
                .unwrap_or_else(|| MonitorSeverity::configured(&monitor.config).into());
            let announced = async {
                let request = self.failure_alarm_request(&monitor, severity).await?;
                alarms
                    .announce_alarm(alarm_id, &request)
                    .await
                    .map_err(CronMonitorError::from)
            }
            .await;
            // One alarm's failure must not hold back the others' pages.
            if let Err(error) = announced {
                let error = error.with_context(
                    "announce cron failure alarm",
                    Some(monitor.project_id),
                    Some(monitor.id),
                );
                tracing::error!(%error, alarm_id, monitor_id = monitor.id, "Cron failure alarm not announced; the next sweep retries it");
            }
        }
        Ok(())
    }
    /// The alarm a failing monitor raises, or announces when escalated.
    async fn failure_alarm_request(
        &self,
        monitor: &CronMonitor,
        severity: crate::AlarmSeverity,
    ) -> Result<crate::FireAlarmRequest, CronMonitorError> {
        let recent = self.runs(monitor.project_id, monitor.id, 1, 0).await?;
        let metadata = serde_json::json!({"cron_monitor_id":monitor.id,"monitor_slug":monitor.slug,"config":monitor.config,"latest_run":recent.first(),"consecutive_failures":monitor.consecutive_failures});
        Ok(crate::FireAlarmRequest {
            project_id:Some(monitor.project_id),environment_id:monitor.environment_id,
            deployment_id:None,container_id:None,service_id:None,
            alarm_type:crate::AlarmType::CronJobFailed,severity,
            // Notifications are throttled by title: the monitor ID keeps a
            // slug shared by another project or environment from throttling
            // this monitor's alarms.
            title:format!("Cron monitor {} (#{}) is failing", monitor.slug, monitor.id),
            message:format!("Latest run: {}. Consecutive failures: {}; consecutive successes: {}. Recovery requires {} successful runs.",recent.first().map(|run|run.status.as_str()).unwrap_or("unknown"),monitor.consecutive_failures,monitor.consecutive_successes,monitor.config["recovery_threshold"]),
            metadata:Some(metadata),
        })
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
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};

    fn reason_for(config: serde_json::Value) -> String {
        let config: MonitorConfig = serde_json::from_value(config).expect("config parses");
        match config.validate(Utc::now()) {
            Err(CronMonitorError::Invalid { reason }) => reason,
            other => panic!("expected an invalid config, got {other:?}"),
        }
    }

    /// #2101: each schedule problem says what is wrong and what is accepted,
    /// instead of one "schedule or timezone is unsupported" for all of them.
    #[test]
    fn every_schedule_failure_has_its_own_message() {
        let crontab =
            |value: &str| serde_json::json!({"schedule": {"type": "crontab", "value": value}});
        let interval = |value: u32, unit: &str| serde_json::json!({"schedule": {"type": "interval", "value": value, "unit": unit}});
        let cases = [
            (crontab("61 * * * *"), "crontab '61 * * * *' is invalid"),
            (crontab("0 0 3 * * *"), "has 6 field(s); use exactly five"),
            (
                serde_json::json!({"schedule": {"type": "crontab", "value": "0 3 * * *"}, "timezone": "Mars/Olympus"}),
                "timezone 'Mars/Olympus' is not an IANA time zone name",
            ),
            (
                interval(2, "fortnight"),
                "interval unit 'fortnight' is not supported; use minute, hour, day or week",
            ),
            (interval(0, "day"), "interval value must be at least 1"),
            (interval(53, "week"), "longer than the maximum of one year"),
        ];
        let mut seen = std::collections::HashSet::new();
        for (config, expected) in cases {
            let reason = reason_for(config.clone());
            assert!(reason.contains(expected), "{config}: {reason}");
            assert!(seen.insert(reason), "messages must differ");
        }
    }

    #[test]
    fn each_limit_names_its_field_and_range_even_past_u32() {
        let schedule = serde_json::json!({"type": "interval", "value": 5, "unit": "minute"});
        let reason = reason_for(serde_json::json!({"schedule": schedule, "checkin_margin": 0}));
        assert_eq!(
            reason,
            "checkin_margin must be between 1 and 40320 minutes; got 0"
        );
        // Past u32 used to be a 422 deserialization error.
        let reason = reason_for(
            serde_json::json!({"schedule": schedule, "checkin_margin": 99_999_999_999_u64}),
        );
        assert_eq!(
            reason,
            "checkin_margin must be between 1 and 40320 minutes; got a larger value"
        );
        let reason =
            reason_for(serde_json::json!({"schedule": schedule, "recovery_threshold": 101}));
        assert_eq!(
            reason,
            "recovery_threshold must be between 1 and 100; got 101"
        );
        let reason = reason_for(serde_json::json!({"schedule": schedule, "max_runtime": -1}));
        assert!(
            reason.starts_with("max_runtime must be between"),
            "{reason}"
        );
    }

    #[test]
    fn a_config_patch_merges_into_the_stored_config() {
        let stored: MonitorConfig = serde_json::from_value(serde_json::json!({
            "schedule": {"type": "crontab", "value": "0 3 * * *"},
            "timezone": "Europe/Madrid",
            "checkin_margin": 5,
            "max_runtime": 30,
            "failure_issue_threshold": 3,
            "recovery_threshold": 2
        }))
        .expect("stored config parses");
        let patch: MonitorConfigPatch = serde_json::from_value(serde_json::json!({
            "schedule": {"type": "crontab", "value": "0 4 * * *"}
        }))
        .expect("patch parses");
        let merged = patch.apply(Some(stored)).expect("merge");
        assert!(
            matches!(merged.schedule, MonitorSchedule::Crontab { ref value } if value == "0 4 * * *")
        );
        assert_eq!(merged.timezone, "Europe/Madrid");
        assert_eq!(merged.checkin_margin, 5);
        assert_eq!(merged.failure_issue_threshold, 3);
        assert_eq!(merged.recovery_threshold, 2);

        // Nothing stored yet: the schedule is required, the rest default.
        assert!(matches!(
            MonitorConfigPatch::default().apply(None),
            Err(CronMonitorError::Invalid { .. })
        ));
        let fresh = MonitorConfigPatch {
            schedule: Some(MonitorSchedule::Interval {
                value: 1,
                unit: "hour".into(),
            }),
            ..Default::default()
        }
        .apply(None)
        .expect("a schedule is enough");
        assert_eq!(fresh.timezone, "UTC");
        assert_eq!(fresh.checkin_margin, 1);
    }

    #[test]
    fn severity_defaults_to_warning_and_a_patch_changes_it() {
        let stored: MonitorConfig = serde_json::from_value(serde_json::json!({
            "schedule": {"type": "crontab", "value": "0 3 * * *"}
        }))
        .expect("a config without severity parses");
        assert_eq!(stored.severity, MonitorSeverity::Warning);
        assert!(serde_json::to_value(&stored)
            .expect("serializes")
            .get("severity")
            .is_none());
        assert_eq!(
            crate::AlarmSeverity::from(stored.severity),
            crate::AlarmSeverity::Warning
        );
        let patch: MonitorConfigPatch =
            serde_json::from_value(serde_json::json!({"severity": "info"})).expect("patch parses");
        let merged = patch.apply(Some(stored)).expect("merge");
        assert_eq!(merged.severity, MonitorSeverity::Info);
        assert_eq!(
            serde_json::to_value(&merged).expect("serializes")["severity"],
            "info"
        );
        assert!(serde_json::from_value::<MonitorConfig>(serde_json::json!({
            "schedule": {"type": "crontab", "value": "0 3 * * *"},
            "severity": "emergency"
        }))
        .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_monitor_raises_its_alarm_at_the_configured_severity() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Cron DB integration unavailable: {e}");
                return;
            }
            Err(e) => panic!("Cron DB setup failed: {e}"),
        };
        let project = temps_entities::projects::ActiveModel {
            name: Set("Synthetic severity".into()),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.connection())
        .await
        .unwrap();
        let service = CronMonitorService::new(db.connection_arc());
        let alarms = crate::AlarmService::new(
            db.connection_arc(),
            Arc::new(Notifications),
            Arc::new(Queue),
        );
        let now = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let failed = |slug: &str, id: char, config: serde_json::Value| MonitorCheckIn {
            id: id.to_string().repeat(32),
            slug: slug.into(),
            status: "error".into(),
            duration: None,
            config: Some(serde_json::from_value(config).unwrap()),
            release: None,
            environment: None,
            trace_id: None,
            span_id: None,
        };
        let schedule = serde_json::json!({"type": "interval", "value": 5, "unit": "minute"});
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![
                    failed(
                        "synthetic-default",
                        'd',
                        serde_json::json!({"schedule": schedule}),
                    ),
                    failed(
                        "synthetic-info",
                        'e',
                        serde_json::json!({"schedule": schedule, "severity": "info"}),
                    ),
                ],
                now,
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let (fired, total) = alarms
            .list_alarms(Some(project.id), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        assert_eq!(total, 2);
        let severity_of = |slug: &str| {
            fired
                .iter()
                .find(|alarm| alarm.metadata.as_ref().unwrap()["monitor_slug"] == slug)
                .unwrap_or_else(|| panic!("no alarm for {slug}"))
                .severity
                .clone()
        };
        assert_eq!(severity_of("synthetic-default"), "warning");
        assert_eq!(severity_of("synthetic-info"), "info");
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_sdk_severity_change_reaches_the_open_alarm_and_no_other() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Cron DB integration unavailable: {e}");
                return;
            }
            Err(e) => panic!("Cron DB setup failed: {e}"),
        };
        let project = temps_entities::projects::ActiveModel {
            name: Set("Synthetic severity change".into()),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.connection())
        .await
        .unwrap();
        let service = CronMonitorService::new(db.connection_arc());
        let alarms = crate::AlarmService::new(
            db.connection_arc(),
            Arc::new(Notifications),
            Arc::new(Queue),
        );
        let now = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let schedule = serde_json::json!({"type": "interval", "value": 5, "unit": "minute"});
        let failed = |slug: &str, id: char, severity: Option<&str>| {
            let mut config = serde_json::json!({"schedule": schedule});
            if let Some(severity) = severity {
                config["severity"] = severity.into();
            }
            MonitorCheckIn {
                id: id.to_string().repeat(32),
                slug: slug.into(),
                status: "error".into(),
                duration: None,
                config: Some(serde_json::from_value(config).unwrap()),
                release: None,
                environment: None,
                trace_id: None,
                span_id: None,
            }
        };
        let open_alarms = || async {
            let (fired, total) = alarms
                .list_alarms(Some(project.id), crate::AlarmFilters::default(), 1, 20)
                .await
                .unwrap();
            assert_eq!(total, 2, "{fired:?}");
            let of = |slug: &str| {
                fired
                    .iter()
                    .find(|alarm| alarm.metadata.as_ref().unwrap()["monitor_slug"] == slug)
                    .unwrap_or_else(|| panic!("no alarm for {slug}"))
                    .clone()
            };
            (of("synthetic-sdk"), of("synthetic-neighbour"))
        };

        // Both monitors are created by SDK check-ins, so the SDK keeps
        // configuring them, and both are failing with an open alarm.
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![
                    failed("synthetic-sdk", 'a', None),
                    failed("synthetic-neighbour", 'b', Some("info")),
                ],
                now,
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let (before, neighbour_before) = open_alarms().await;
        assert_eq!(before.severity, "warning");
        assert_eq!(neighbour_before.severity, "info");

        // The next failing check-in raises the monitor's severity.
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![failed("synthetic-sdk", 'c', Some("critical"))],
                now + Duration::minutes(5),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let (after, neighbour_after) = open_alarms().await;
        assert_eq!(after.id, before.id, "the open alarm is kept, not re-fired");
        assert_eq!(after.status, "firing");
        assert_eq!(after.severity, "critical");
        // The neighbour's alarm is not rewritten.
        assert_eq!(neighbour_after.id, neighbour_before.id);
        assert_eq!(neighbour_after.severity, "info");
        assert_eq!(neighbour_after.updated_at, neighbour_before.updated_at);
    }
    /// A project in a fresh database, or `None` when no container runtime is available.
    async fn severity_project(name: &str) -> Option<(temps_test_utils::TestDatabase, i32)> {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Cron DB integration unavailable: {e}");
                return None;
            }
            Err(e) => panic!("Cron DB setup failed: {e}"),
        };
        let project = temps_entities::projects::ActiveModel {
            name: Set(name.into()),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.connection())
        .await
        .unwrap();
        Some((db, project.id))
    }
    /// An SDK check-in configuring a five-minute interval at `severity`.
    fn severity_check_in(
        slug: &str,
        id: char,
        status: &str,
        severity: Option<&str>,
    ) -> MonitorCheckIn {
        let mut config = serde_json::json!({
            "schedule": {"type": "interval", "value": 5, "unit": "minute"}
        });
        if let Some(severity) = severity {
            config["severity"] = severity.into();
        }
        MonitorCheckIn {
            id: id.to_string().repeat(32),
            slug: slug.into(),
            status: status.into(),
            duration: None,
            config: Some(serde_json::from_value(config).unwrap()),
            release: None,
            environment: None,
            trace_id: None,
            span_id: None,
        }
    }
    fn severity_epoch() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_check_in_that_raises_severity_reaches_the_open_alarm() {
        let Some((db, project)) = severity_project("Synthetic start severity").await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let alarms = crate::AlarmService::new(
            db.connection_arc(),
            Arc::new(Notifications),
            Arc::new(Queue),
        );
        let now = severity_epoch();
        service
            .ingest_at(
                project,
                None,
                None,
                vec![severity_check_in("synthetic-start", 'a', "error", None)],
                now,
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        // An on-time start records no result, so nothing else queues the sync.
        service
            .ingest_at(
                project,
                None,
                None,
                vec![severity_check_in(
                    "synthetic-start",
                    'b',
                    "in_progress",
                    Some("critical"),
                )],
                now + Duration::minutes(5),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let (open, total) = alarms
            .list_alarms(Some(project), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        assert_eq!(total, 1, "{open:?}");
        assert_eq!(open[0].status, "firing");
        assert_eq!(open[0].severity, "critical");
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raising_an_open_alarm_notifies_and_its_recovery_reaches_every_announced_severity() {
        let Some((db, project)) = severity_project("Synthetic escalation").await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let sent = Arc::new(Recorded::default());
        let alarms = crate::AlarmService::new(db.connection_arc(), sent.clone(), Arc::new(Queue));
        let now = severity_epoch();
        let fail = |id: char, severity: Option<&'static str>, minutes: i64| {
            let service = &service;
            async move {
                service
                    .ingest_at(
                        project,
                        None,
                        None,
                        vec![severity_check_in(
                            "synthetic-escalation",
                            id,
                            "error",
                            severity,
                        )],
                        now + Duration::minutes(minutes),
                    )
                    .await
                    .unwrap();
            }
        };
        fail('a', None, 0).await;
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.severities(), vec![Some("warning".to_string())]);

        fail('b', Some("critical"), 5).await;
        service.sync_alarms(&alarms).await.unwrap();
        let notices = sent.all();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert_eq!(notices[1].severity.as_deref(), Some("critical"));
        assert_eq!(notices[1].title, notices[0].title);
        assert!(!notices[1].bypass_throttling);

        // Lowering it waits for the next alarm: the critical route that was
        // paged must still hear of this failure's recovery.
        fail('c', Some("info"), 10).await;
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.all().len(), 2, "lowering the severity notifies no one");
        let (open, total) = alarms
            .list_alarms(Some(project), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        assert_eq!(total, 1, "the open alarm is kept, not re-fired");
        assert_eq!(open[0].severity, "critical");

        // The recovery reaches the warning route that heard of the failure
        // and the critical route that heard of its escalation.
        service
            .ingest_at(
                project,
                None,
                None,
                vec![severity_check_in(
                    "synthetic-escalation",
                    'd',
                    "ok",
                    Some("info"),
                )],
                now + Duration::minutes(15),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        // One recovery, routed at both, rendered as an ordinary notice.
        let recoveries: Vec<_> = sent.all().into_iter().skip(2).collect();
        assert_eq!(recoveries.len(), 1, "{recoveries:?}");
        assert!(recoveries[0].title.starts_with("Resolved: "));
        assert_eq!(recoveries[0].severity, None);
        assert_eq!(
            sent.routed_at()[2],
            Some(vec!["warning".to_string(), "critical".to_string()])
        );
    }
    /// A silenced alarm that an SDK check-in raises takes the new severity
    /// but pages no one at it, and its recovery stays on the routes that
    /// heard of the failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raising_a_silenced_alarm_pages_no_one() {
        let Some((db, project)) = severity_project("Synthetic silenced escalation").await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let sent = Arc::new(Recorded::default());
        let alarms = crate::AlarmService::new(db.connection_arc(), sent.clone(), Arc::new(Queue));
        let now = severity_epoch();
        let check_in = |id: char, status: &'static str, severity: &'static str, minutes: i64| {
            let service = &service;
            async move {
                service
                    .ingest_at(
                        project,
                        None,
                        None,
                        vec![severity_check_in(
                            "synthetic-silenced",
                            id,
                            status,
                            Some(severity),
                        )],
                        now + Duration::minutes(minutes),
                    )
                    .await
                    .unwrap();
            }
        };
        check_in('a', "error", "warning", 0).await;
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.severities(), vec![Some("warning".to_string())]);
        let (open, _) = alarms
            .list_alarms(Some(project), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        alarms
            .silence_alarm(open[0].id, Some(project), Duration::hours(1))
            .await
            .unwrap();

        check_in('b', "error", "critical", 5).await;
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.all().len(), 1, "a silenced alarm pages no one");
        let (open, total) = alarms
            .list_alarms(Some(project), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        assert_eq!(total, 1, "{open:?}");
        assert_eq!(open[0].severity, "critical", "it still shows its severity");

        check_in('c', "ok", "critical", 10).await;
        service.sync_alarms(&alarms).await.unwrap();
        let recoveries: Vec<_> = sent.all().into_iter().skip(1).collect();
        assert_eq!(recoveries.len(), 1, "{recoveries:?}");
        assert!(recoveries[0].title.starts_with("Resolved: "));
        assert_eq!(
            sent.routed_at()[1],
            Some(vec!["warning".to_string()]),
            "the critical routes never heard of this failure"
        );
    }
    /// Raising a failing monitor's severity from the console or the API
    /// keeps it failing and escalates its open alarm; it must not reset the
    /// monitor, which would resolve the alarm while the job still fails.
    /// Changing its schedule still resets it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_managed_severity_change_escalates_a_failing_monitor_without_resolving_it() {
        let Some((db, project)) = severity_project("Synthetic managed severity").await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let sent = Arc::new(Recorded::default());
        let alarms = crate::AlarmService::new(db.connection_arc(), sent.clone(), Arc::new(Queue));
        service
            .ingest_at(
                project,
                None,
                None,
                vec![severity_check_in("synthetic-managed", 'a', "error", None)],
                severity_epoch(),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.severities(), vec![Some("warning".to_string())]);
        let monitor = service.list(project, 20, 0).await.unwrap().remove(0);

        let patch = |config: serde_json::Value| UpdateCronMonitor {
            config: Some(serde_json::from_value(config).unwrap()),
            enabled: None,
        };
        let updated = service
            .update_monitor(
                project,
                monitor.id,
                patch(serde_json::json!({"severity": "critical"})),
            )
            .await
            .unwrap();
        assert_eq!(
            updated.status, "failing",
            "a severity change keeps the health"
        );
        service.sync_alarms(&alarms).await.unwrap();
        let notices = sent.all();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            !notices[1].title.starts_with("Resolved: "),
            "the job still fails: {:?}",
            notices[1]
        );
        assert_eq!(notices[1].severity.as_deref(), Some("critical"));
        let (open, total) = alarms
            .list_alarms(Some(project), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        assert_eq!(total, 1, "{open:?}");
        assert_eq!(open[0].status, "firing");
        assert_eq!(open[0].severity, "critical");

        let rescheduled = service
            .update_monitor(
                project,
                monitor.id,
                patch(serde_json::json!({
                    "schedule": {"type": "interval", "value": 10, "unit": "minute"}
                })),
            )
            .await
            .unwrap();
        assert_eq!(
            rescheduled.status, "unknown",
            "a schedule change still resets"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_a_critical_cron_alarm_by_hand_recovers_on_its_critical_routes() {
        let Some((db, project)) = severity_project("Synthetic manual recovery").await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let sent = Arc::new(Recorded::default());
        let alarms = crate::AlarmService::new(db.connection_arc(), sent.clone(), Arc::new(Queue));
        service
            .ingest_at(
                project,
                None,
                None,
                vec![severity_check_in(
                    "synthetic-manual",
                    'a',
                    "error",
                    Some("critical"),
                )],
                severity_epoch(),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let (open, _) = alarms
            .list_alarms(Some(project), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        // The path an operator's resolve and a monitor deletion take.
        alarms
            .resolve_alarm(open[0].id, Some(project))
            .await
            .unwrap();
        let notices = sent.all();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[1].title.starts_with("Resolved: "));
        assert_eq!(sent.routed_at()[1], Some(vec!["critical".to_string()]));
        assert_eq!(
            notices[1].severity, None,
            "an all-clear is not a critical event"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn monitors_sharing_a_slug_notify_under_their_own_titles() {
        let Some((db, project)) = severity_project("Synthetic shared slug").await else {
            return;
        };
        let other = temps_entities::projects::ActiveModel {
            name: Set("Synthetic shared slug elsewhere".into()),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.connection())
        .await
        .unwrap()
        .id;
        let service = CronMonitorService::new(db.connection_arc());
        let sent = Arc::new(Recorded::default());
        let alarms = crate::AlarmService::new(db.connection_arc(), sent.clone(), Arc::new(Queue));
        for (owner, id) in [(project, 'a'), (other, 'b')] {
            service
                .ingest_at(
                    owner,
                    None,
                    None,
                    vec![severity_check_in(
                        "nightly-synthetic",
                        id,
                        "error",
                        Some("critical"),
                    )],
                    severity_epoch(),
                )
                .await
                .unwrap();
        }
        service.sync_alarms(&alarms).await.unwrap();
        let notices = sent.all();
        assert_eq!(notices.len(), 2, "{notices:?}");
        // Notifications are throttled by title, so equal titles would let
        // the first project's page hold back the second's.
        assert_ne!(notices[0].title, notices[1].title);
        for notice in &notices {
            assert!(
                notice
                    .title
                    .starts_with("Cron monitor nightly-synthetic (#"),
                "{notice:?}"
            );
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_critical_monitor_keeps_the_backoff_and_recovers_on_its_routes() {
        let Some((db, project)) = severity_project("Synthetic critical recovery").await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let sent = Arc::new(Recorded::default());
        let alarms = crate::AlarmService::new(db.connection_arc(), sent.clone(), Arc::new(Queue));
        let now = severity_epoch();
        service
            .ingest_at(
                project,
                None,
                None,
                vec![severity_check_in(
                    "synthetic-critical",
                    'a',
                    "error",
                    Some("critical"),
                )],
                now,
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let fired = sent.all();
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert_eq!(fired[0].severity.as_deref(), Some("critical"));
        // A relapse inside the backoff window must not page the route again.
        assert!(!fired[0].bypass_throttling);

        service
            .ingest_at(
                project,
                None,
                None,
                vec![severity_check_in(
                    "synthetic-critical",
                    'b',
                    "ok",
                    Some("critical"),
                )],
                now + Duration::minutes(5),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let notices = sent.all();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[1].title.starts_with("Resolved: "),
            "{:?}",
            notices[1]
        );
        // The recovery is routed like the failure, not as a warning, but
        // does not itself render as a critical event.
        assert_eq!(sent.routed_at()[1], Some(vec!["critical".to_string()]));
        assert_eq!(notices[1].severity, None);
    }
    /// Fails the first `failures` pages as a lookup the pool had no
    /// connection for would, then accepts them as `provider:1`. Each send
    /// also runs `SELECT 'during send'` on `db`: a mock database logs it
    /// inside a transaction exactly when one is open.
    struct Flaky {
        db: Arc<DatabaseConnection>,
        failures: std::sync::Mutex<u32>,
        pages: std::sync::Mutex<Vec<String>>,
        recoveries: std::sync::Mutex<Vec<Vec<String>>>,
    }
    impl Flaky {
        fn new(db: Arc<DatabaseConnection>, failures: u32) -> Arc<Self> {
            Arc::new(Self {
                db,
                failures: std::sync::Mutex::new(failures),
                pages: Default::default(),
                recoveries: Default::default(),
            })
        }
        fn pages(&self) -> usize {
            self.pages.lock().unwrap().len()
        }
        async fn probe(&self) {
            let _ = self.db.execute(sql("SELECT 'during send'", vec![])).await;
        }
    }
    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for Flaky {
        async fn send_notification(
            &self,
            _: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            panic!("a cron alarm is not sent untracked")
        }
        async fn send_notification_tracked(
            &self,
            notification: temps_core::notifications::NotificationData,
            _: bool,
        ) -> Result<
            temps_core::notifications::TrackedDelivery,
            temps_core::notifications::NotificationError,
        > {
            self.probe().await;
            self.pages.lock().unwrap().push(notification.title);
            let mut failures = self.failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(temps_core::notifications::NotificationError::SendError(
                    "load the previous notification: pool timed out".into(),
                ));
            }
            Ok(temps_core::notifications::TrackedDelivery::Accepted(vec![
                "provider:1".into(),
            ]))
        }
        async fn send_notification_to(
            &self,
            _: temps_core::notifications::NotificationData,
            destinations: &[String],
            _: &str,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            self.probe().await;
            self.recoveries.lock().unwrap().push(destinations.to_vec());
            Ok(())
        }
        async fn send_email(
            &self,
            _: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(true)
        }
    }
    type MockRow = std::collections::BTreeMap<&'static str, sea_orm::Value>;
    fn mock_monitor(status: &str, extra: &[(&'static str, sea_orm::Value)]) -> MockRow {
        let now = Utc::now();
        let mut row: MockRow = [
            ("id", 4.into()),
            ("project_id", 9.into()),
            ("environment_id", None::<i32>.into()),
            ("slug", "synthetic-sweep".into()),
            (
                "config",
                serde_json::json!({"severity": "critical", "recovery_threshold": 1}).into(),
            ),
            ("status", status.into()),
            ("consecutive_failures", 1.into()),
            ("consecutive_successes", 0.into()),
            ("next_expected_at", now.into()),
            ("next_check_at", now.into()),
            ("last_check_in_at", None::<DateTime<Utc>>.into()),
            ("enabled", true.into()),
            ("managed_config", false.into()),
            ("alarm_id", None::<i32>.into()),
        ]
        .into();
        row.extend(extra.iter().cloned());
        row
    }
    fn mock_alarm(status: &str, metadata: serde_json::Value) -> temps_entities::alarms::Model {
        temps_entities::alarms::Model {
            id: 7,
            project_id: Some(9),
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: "cron_job_failed".into(),
            severity: "critical".into(),
            status: status.into(),
            title: "Cron monitor synthetic-sweep (#4) is failing".into(),
            message: None,
            metadata: Some(metadata),
            fired_at: Utc::now(),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }
    /// A sweep commits monitor and alarm state before it sends anything, so
    /// a page never waits for a connection the sweep itself holds. A page
    /// that could not be sent is not recorded as announced: the alarm owes
    /// it, and the next sweep sends it again.
    #[tokio::test]
    async fn a_failed_page_is_retried_by_the_next_sweep_with_no_transaction_open() {
        let none = Vec::<MockRow>::new;
        let due = [
            ("due_alarm_id", 7.into()),
            ("due_severity", "critical".into()),
        ];
        let active = [
            ("active_alarm_id", 7.into()),
            ("active_alarm_severity", "critical".into()),
        ];
        let not_open = [
            ("active_alarm_id", None::<i32>.into()),
            ("active_alarm_severity", None::<String>.into()),
        ];
        let owing = |due: serde_json::Value| {
            mock_alarm(
                "firing",
                serde_json::json!({"_announced_destinations": [], "_announcement_due": due}),
            )
        };
        let paged = |status| {
            mock_alarm(
                status,
                serde_json::json!({"_announced_destinations": ["provider:1"]}),
            )
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(DatabaseBackend::Postgres)
                // First sweep: the failing monitor has no alarm, open or
                // unlinked, no run and no cooldown, so one is inserted.
                .append_query_results([vec![mock_monitor("failing", &not_open)]])
                .append_query_results([none(), none()])
                .append_query_results([[MockRow::from([("num_items", 0_i64.into())])]])
                .append_query_results([[owing(serde_json::json!({}))]])
                // It owes its page: monitor, run, alarm and project.
                .append_query_results([vec![mock_monitor("failing", &due)], none()])
                .append_query_results([[owing(serde_json::json!({}))]])
                .append_query_results([none()])
                // Second sweep: nothing pending, the page still owed; the
                // last row is the record of who accepted it.
                .append_query_results([none(), vec![mock_monitor("failing", &due)], none()])
                .append_query_results([[owing(
                    serde_json::json!({"attempts": 1, "retry_at": Utc::now()}),
                )]])
                .append_query_results([none(), vec![MockRow::from([("id", 7.into())])]])
                // Third sweep: recovered. The alarm is read, closed and its
                // project read; no page is owed.
                .append_query_results([vec![mock_monitor("ok", &active)]])
                .append_query_results([[paged("firing")], [paged("resolved")]])
                .append_query_results([none(), none()])
                .append_exec_results(vec![
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    };
                    8
                ])
                .into_connection(),
        );
        let service = CronMonitorService::new(db.clone());
        let sent = Flaky::new(db.clone(), 1);
        let alarms = crate::AlarmService::new(db.clone(), sent.clone(), Arc::new(Queue));

        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.pages(), 1);
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.pages(), 2, "the failed page is sent again");
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.pages(), 2);
        assert_eq!(
            *sent.recoveries.lock().unwrap(),
            vec![vec!["provider:1".to_string()]]
        );

        drop((service, alarms, sent));
        let log = Arc::try_unwrap(db)
            .expect("the services released their handles")
            .into_transaction_log();
        let sent_in: Vec<usize> = log
            .iter()
            .filter(|transaction| {
                transaction
                    .statements()
                    .iter()
                    .any(|statement| statement.sql == "SELECT 'during send'")
            })
            .map(|transaction| transaction.statements().len())
            .collect();
        assert_eq!(
            sent_in,
            vec![1, 1, 1],
            "each send ran outside any transaction: {log:?}"
        );
        let writes: Vec<&str> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| statement.sql.as_str())
            .filter(|sql| sql.starts_with("UPDATE alarms"))
            .collect();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert!(
            writes[0].contains("jsonb_set(metadata,'{_announcement_due}'"),
            "the failed page stays owed: {writes:?}"
        );
        assert!(
            writes[1].contains("_announced_destinations"),
            "the accepted one is recorded: {writes:?}"
        );
    }
    /// The same against a real database, through the alarm's own state: a
    /// page is retried until accepted and then not repeated, and one still
    /// owed when an operator resolves the alarm is dropped with it, without
    /// raising the alarm again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owed_page_is_retried_until_accepted_or_the_alarm_is_resolved() {
        let Some((db, project)) = severity_project("Synthetic owed page").await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let sent = Flaky::new(db.connection_arc(), 1);
        let alarms = crate::AlarmService::new(db.connection_arc(), sent.clone(), Arc::new(Queue))
            .with_cooldown(Duration::zero());
        let fail = |slug: &'static str, id: char| {
            let service = &service;
            async move {
                service
                    .ingest_at(
                        project,
                        None,
                        None,
                        vec![severity_check_in(slug, id, "error", Some("critical"))],
                        severity_epoch(),
                    )
                    .await
                    .unwrap();
            }
        };
        let list = || alarms.list_alarms(Some(project), crate::AlarmFilters::default(), 1, 20);

        fail("synthetic-owed", 'a').await;
        service.sync_alarms(&alarms).await.unwrap();
        let (open, _) = list().await.unwrap();
        let metadata = open[0].metadata.clone().unwrap();
        assert_eq!(metadata["_announced_destinations"], serde_json::json!([]));
        assert_eq!(metadata["_announcement_due"]["attempts"], 1);

        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.pages(), 2);
        let (open, total) = list().await.unwrap();
        assert_eq!(total, 1, "the retry announces the same alarm");
        let metadata = open[0].metadata.clone().unwrap();
        assert_eq!(
            metadata["_announced_destinations"],
            serde_json::json!(["provider:1"])
        );
        assert!(metadata.get("_announcement_due").is_none(), "{metadata}");
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.pages(), 2, "an accepted page is not repeated");

        *sent.failures.lock().unwrap() = 1;
        fail("synthetic-dropped", 'b').await;
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.pages(), 3);
        let (open, _) = list().await.unwrap();
        let dropped = open
            .iter()
            .find(|alarm| alarm.title.contains("synthetic-dropped"))
            .unwrap();
        alarms
            .resolve_alarm(dropped.id, Some(project))
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(sent.pages(), 3);
        assert_eq!(list().await.unwrap().1, 2, "it is not raised again");
        assert!(sent.recoveries.lock().unwrap().is_empty());
    }
    /// Records every notification sent and, for a routed send, the
    /// severities it was routed at.
    #[derive(Default)]
    pub(super) struct Recorded(
        std::sync::Mutex<
            Vec<(
                temps_core::notifications::NotificationData,
                Option<Vec<String>>,
            )>,
        >,
    );
    impl Recorded {
        fn all(&self) -> Vec<temps_core::notifications::NotificationData> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(sent, _)| sent.clone())
                .collect()
        }
        fn severities(&self) -> Vec<Option<String>> {
            self.all().into_iter().map(|sent| sent.severity).collect()
        }
        /// The severities each notification was routed at; `None` for a
        /// plain send, routed at its own severity.
        fn routed_at(&self) -> Vec<Option<Vec<String>>> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(_, routed)| routed.clone())
                .collect()
        }
    }
    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for Recorded {
        async fn send_notification(
            &self,
            notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            self.0.lock().unwrap().push((notification, None));
            Ok(())
        }
        async fn send_notification_routed_at(
            &self,
            notification: temps_core::notifications::NotificationData,
            severities: &[String],
        ) -> Result<(), temps_core::notifications::NotificationError> {
            self.0
                .lock()
                .unwrap()
                .push((notification, Some(severities.to_vec())));
            Ok(())
        }
        async fn send_email(
            &self,
            _: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(true)
        }
    }
    pub(super) struct Notifications;
    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for Notifications {
        async fn send_notification(
            &self,
            _: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn send_email(
            &self,
            _: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
        }
    }
    pub(super) struct Queue;
    #[async_trait::async_trait]
    impl temps_core::JobQueue for Queue {
        async fn send(&self, _: temps_core::Job) -> Result<(), temps_core::jobs::QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            panic!("unused in cron monitor test")
        }
    }
    #[test]
    fn storage_errors_preserve_operation_scope_source_and_retry_policy() {
        use std::error::Error;
        let error = CronMonitorError::from(DbErr::Conn(sea_orm::RuntimeErr::Internal(
            "synthetic unavailable".into(),
        )))
        .with_context("persist check-in", Some(17), Some(23));
        let message = error.to_string();
        for expected in ["persist check-in", "17", "23", "synthetic unavailable"] {
            assert!(message.contains(expected), "{message}");
        }
        assert!(error.is_retryable());
        assert!(error.source().is_some());
        let permanent = CronMonitorError::from(DbErr::Type("synthetic invalid type".into()))
            .with_context("read monitor", Some(17), Some(23));
        assert!(!permanent.is_retryable());
        let alarm = CronMonitorError::from(crate::AlarmError::Database {
            operation: "insert alarm".into(),
            reason: "synthetic alarm storage failure".into(),
        })
        .with_context("raise cron failure alarm", Some(17), Some(23));
        for expected in [
            "raise cron failure alarm",
            "17",
            "23",
            "insert alarm",
            "synthetic alarm storage failure",
        ] {
            assert!(alarm.to_string().contains(expected));
        }
        assert!(alarm.source().is_some());
    }

    #[test]
    fn schedules_validate_timezone_units_and_minute_precision() {
        let now = DateTime::parse_from_rfc3339("2026-03-29T00:59:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let config:MonitorConfig=serde_json::from_value(serde_json::json!({"schedule":{"type":"crontab","value":"0 3 * * *"},"timezone":"Europe/Madrid"})).unwrap();
        assert_eq!(
            config.next_after(now).unwrap().to_rfc3339(),
            "2026-03-29T01:00:00+00:00"
        );
        let monday = DateTime::parse_from_rfc3339("2026-10-19T00:01:00Z")
            .unwrap()
            .with_timezone(&Utc);
        for (expression, expected) in [
            ("0 0 * * 0", "2026-10-25T00:00:00+00:00"),
            ("0 0 * * 7", "2026-10-25T00:00:00+00:00"),
            ("0 0 * * 1-5", "2026-10-20T00:00:00+00:00"),
            ("0 0 1 * 1", "2026-10-26T00:00:00+00:00"),
        ] {
            let config: MonitorConfig = serde_json::from_value(
                serde_json::json!({"schedule":{"type":"crontab","value":expression}}),
            )
            .unwrap();
            assert_eq!(
                config.next_after(monday).unwrap().to_rfc3339(),
                expected,
                "Unix crontab {expression}"
            );
        }
        for value in [
            serde_json::json!({"schedule":{"type":"interval","value":0,"unit":"minute"}}),
            serde_json::json!({"schedule":{"type":"interval","value":1,"unit":"second"}}),
            serde_json::json!({"schedule":{"type":"crontab","value":"* * * * * *"}}),
            serde_json::json!({"schedule":{"type":"crontab","value":"0 0 31 2 *"}}),
            serde_json::json!({"schedule":{"type":"crontab","value":"* * * * *"},"timezone":"invalid"}),
        ] {
            assert!(serde_json::from_value::<MonitorConfig>(value)
                .unwrap()
                .validate(now)
                .is_err());
        }
    }
    /// croner 5.0.2 refuses an empty list entry that earlier releases
    /// ignored. A schedule in that form is refused when saved, with the
    /// parser's reason, rather than stored and broken later.
    #[test]
    fn a_crontab_with_an_empty_list_entry_is_refused_on_save() {
        for value in ["5, * * * *", "0 ,3 * * *", "0 1,,3 * * *"] {
            let reason =
                reason_for(serde_json::json!({"schedule": {"type": "crontab", "value": value}}));
            assert!(
                reason.contains(&format!("crontab '{value}' is invalid"))
                    && reason.contains("Empty field or list entry"),
                "{value}: {reason}"
            );
        }
    }

    /// A migrated database and a project in it, or `None` when no container
    /// runtime is available.
    async fn database_with_project() -> Option<(
        temps_test_utils::TestDatabase,
        temps_entities::projects::Model,
    )> {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Cron DB integration unavailable: {e}");
                return None;
            }
            Err(e) => panic!("Cron DB setup failed: {e}"),
        };
        let project = temps_entities::projects::ActiveModel {
            name: Set("Synthetic monitors".into()),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.connection())
        .await
        .unwrap();
        Some((db, project))
    }

    /// A check-in to `slug`, carrying `schedule` as its monitor's crontab
    /// when given.
    fn sdk_check_in(slug: &str, id: char, status: &str, schedule: Option<&str>) -> MonitorCheckIn {
        MonitorCheckIn {
            id: id.to_string().repeat(32),
            slug: slug.into(),
            status: status.into(),
            duration: None,
            config: schedule.map(|value| {
                serde_json::from_value(serde_json::json!({
                    "schedule": {"type": "crontab", "value": value},
                    "max_runtime": 5,
                }))
                .unwrap()
            }),
            release: None,
            environment: None,
            trace_id: None,
            span_id: None,
        }
    }

    /// Store `value` as monitor `id`'s crontab, as an earlier cron parser
    /// accepted it, and return the stored configuration.
    async fn store_legacy_schedule(
        db: &temps_test_utils::TestDatabase,
        id: i32,
        value: &str,
    ) -> serde_json::Value {
        let config = serde_json::json!({
            "schedule": {"type": "crontab", "value": value},
            "timezone": "UTC", "checkin_margin": 1, "max_runtime": 5,
            "failure_issue_threshold": 1, "recovery_threshold": 1
        });
        db.connection()
            .execute(sql(
                "UPDATE cron_monitors SET config=$2 WHERE id=$1",
                vec![id.into(), config.clone().into()],
            ))
            .await
            .unwrap();
        config
    }

    /// A started run still times out on a monitor whose stored schedule no
    /// longer parses: timing out needs no schedule, so only the missed-start
    /// check is skipped. The failure is recorded for alarm sync, and the
    /// monitor is looked at again by its next started run's deadline rather
    /// than an hour later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unparsable_stored_schedule_still_times_out_started_runs() {
        let Some((db, project)) = database_with_project().await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let hung = sdk_check_in("legacy-job", '1', "in_progress", Some("5 * * * *"));
        service
            .ingest_at(project.id, None, None, vec![hung], start)
            .await
            .unwrap();
        let running = sdk_check_in("legacy-job", '2', "in_progress", Some("5 * * * *"));
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![running],
                start + Duration::minutes(3),
            )
            .await
            .unwrap();
        let id = service.list(project.id, 100, 0).await.unwrap()[0].id;
        store_legacy_schedule(&db, id, "5, * * * *").await;

        // The first run's deadline (00:05) and the expected start (00:05,
        // one minute's margin) have passed; the second run's (00:08) has not.
        let now = start + Duration::minutes(6);
        assert_eq!(service.detect_due(now).await.unwrap(), 1);

        let runs = service.runs(project.id, id, 100, 0).await.unwrap();
        let status_of = |check_in: char| {
            runs.iter()
                .find(|run| run.check_in_id == check_in.to_string().repeat(32))
                .map(|run| run.status.clone())
                .unwrap()
        };
        assert_eq!(status_of('1'), "timeout");
        assert_eq!(status_of('2'), "in_progress");
        assert!(runs.iter().all(|run| run.status != "missed"), "{runs:?}");
        let row = db
            .connection()
            .query_one(sql(
                "SELECT status, alarm_pending, next_check_at FROM cron_monitors WHERE id=$1",
                vec![id.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<String>("", "status").unwrap(), "failing");
        assert!(row.try_get::<bool>("", "alarm_pending").unwrap());
        assert_eq!(
            row.try_get::<DateTime<Utc>>("", "next_check_at").unwrap(),
            start + Duration::minutes(8),
            "looked at again by the running run's deadline"
        );
    }

    /// A monitor whose stored configuration does not decode cannot time out
    /// its started runs, so their overdue deadlines must not bring its next
    /// look forward: it would come due on every tick, and enough such
    /// monitors would take every batch slot from the healthy ones. It waits
    /// the full retry interval, and a healthy monitor due in the same batch
    /// is still checked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_undecodable_configuration_with_overdue_runs_is_not_due_every_tick() {
        let Some((db, project)) = database_with_project().await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let hung = sdk_check_in("undecodable-job", '1', "in_progress", Some("5 * * * *"));
        let healthy = sdk_check_in("healthy-job", '2', "ok", Some("5 * * * *"));
        service
            .ingest_at(project.id, None, None, vec![hung, healthy], start)
            .await
            .unwrap();
        let monitors = service.list(project.id, 100, 0).await.unwrap();
        let id_of = |slug: &str| monitors.iter().find(|m| m.slug == slug).unwrap().id;
        let (undecodable, healthy) = (id_of("undecodable-job"), id_of("healthy-job"));
        let stored = serde_json::json!({"schedule": {"type": "unknown"}});
        db.connection()
            .execute(sql(
                "UPDATE cron_monitors SET config=$2 WHERE id=$1",
                vec![undecodable.into(), stored.clone().into()],
            ))
            .await
            .unwrap();

        // The started run's deadline (00:05) and both expected starts (00:05,
        // one minute's margin) have passed.
        let now = start + Duration::minutes(6);
        assert_eq!(service.detect_due(now).await.unwrap(), 2);
        let runs = service.runs(project.id, healthy, 100, 0).await.unwrap();
        assert!(runs.iter().any(|run| run.status == "missed"), "{runs:?}");

        let row = db
            .connection()
            .query_one(sql(
                "SELECT config, next_check_at FROM cron_monitors WHERE id=$1",
                vec![undecodable.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.try_get::<serde_json::Value>("", "config").unwrap(),
            stored
        );
        assert_eq!(
            row.try_get::<DateTime<Utc>>("", "next_check_at").unwrap(),
            now + Duration::minutes(UNEVALUABLE_MONITOR_RETRY_MINUTES),
            "not brought forward to the overdue deadline"
        );
        assert_eq!(
            service
                .detect_due(now + Duration::seconds(15))
                .await
                .unwrap(),
            0,
            "neither monitor is due on the next tick"
        );
    }

    /// A monitor its SDK configures can be repaired by the SDK: once it is
    /// overdue with a stored schedule that no longer parses, a check-in
    /// without a schedule is still stored, and one carrying a new schedule
    /// replaces the stored one. Before, both were refused with the old
    /// schedule's parse error, and only an edit in Temps recovered it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_sdk_check_in_repairs_an_unparsable_stored_schedule() {
        let Some((db, project)) = database_with_project().await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![sdk_check_in("legacy-job", '1', "ok", Some("5 * * * *"))],
                start,
            )
            .await
            .unwrap();
        let id = service.list(project.id, 100, 0).await.unwrap()[0].id;
        let legacy = store_legacy_schedule(&db, id, "5, * * * *").await;
        let overdue = start + Duration::hours(2);

        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![sdk_check_in("legacy-job", '2', "ok", None)],
                overdue,
            )
            .await
            .expect("a check-in without a schedule is stored");
        async fn read(
            db: &temps_test_utils::TestDatabase,
            id: i32,
        ) -> (serde_json::Value, DateTime<Utc>) {
            let row = db
                .connection()
                .query_one(sql(
                    "SELECT config, next_expected_at FROM cron_monitors WHERE id=$1",
                    vec![id.into()],
                ))
                .await
                .unwrap()
                .unwrap();
            (
                row.try_get("", "config").unwrap(),
                row.try_get("", "next_expected_at").unwrap(),
            )
        }
        assert_eq!(read(&db, id).await.0, legacy, "left as stored");

        let repaired = overdue + Duration::minutes(1);
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![sdk_check_in("legacy-job", '3', "ok", Some("5 * * * *"))],
                repaired,
            )
            .await
            .expect("a check-in carrying a new schedule is stored");
        let (config, next_expected_at) = read(&db, id).await;
        assert_eq!(config["schedule"]["value"], "5 * * * *");
        assert_eq!(
            next_expected_at,
            DateTime::parse_from_rfc3339("2026-10-19T02:05:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        let runs = service.runs(project.id, id, 100, 0).await.unwrap();
        assert_eq!(runs.iter().filter(|run| run.status == "ok").count(), 3);
    }

    /// A monitor its SDK configures can be repaired by the SDK even when its
    /// stored configuration does not decode at all: a check-in carrying a
    /// valid configuration replaces it. A check-in without one, and any
    /// check-in to a monitor configured in Temps, still gets the typed error
    /// naming the monitor, and the stored configuration is left as it was.
    /// Before, every check-in was refused, so only an edit in Temps
    /// recovered an SDK-configured monitor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_sdk_check_in_repairs_an_undecodable_stored_configuration() {
        let Some((db, project)) = database_with_project().await else {
            return;
        };
        let service = CronMonitorService::new(db.connection_arc());
        let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![
                    sdk_check_in("sdk-job", '1', "ok", Some("5 * * * *")),
                    sdk_check_in("managed-job", '2', "ok", Some("5 * * * *")),
                ],
                start,
            )
            .await
            .unwrap();
        let monitors = service.list(project.id, 100, 0).await.unwrap();
        let id_of = |slug: &str| monitors.iter().find(|m| m.slug == slug).unwrap().id;
        let (sdk, managed) = (id_of("sdk-job"), id_of("managed-job"));
        let undecodable = serde_json::json!({"schedule": {"type": "unknown"}});
        db.connection()
            .execute(sql(
                "UPDATE cron_monitors SET config=$2, managed_config=(id=$3) WHERE id IN ($1, $3)",
                vec![sdk.into(), undecodable.clone().into(), managed.into()],
            ))
            .await
            .unwrap();
        let stored = |id: i32| {
            let db = &db;
            async move {
                db.connection()
                    .query_one(sql(
                        "SELECT config FROM cron_monitors WHERE id=$1",
                        vec![id.into()],
                    ))
                    .await
                    .unwrap()
                    .unwrap()
                    .try_get::<serde_json::Value>("", "config")
                    .unwrap()
            }
        };
        let later = start + Duration::hours(2);

        let error = service
            .ingest_at(
                project.id,
                None,
                None,
                vec![sdk_check_in("sdk-job", '3', "ok", None)],
                later,
            )
            .await
            .expect_err("nothing replaces the configuration");
        assert!(
            matches!(error, CronMonitorError::StoredConfiguration { monitor_id } if monitor_id == sdk),
            "{error:?}"
        );
        let error = service
            .ingest_at(
                project.id,
                None,
                None,
                vec![sdk_check_in("managed-job", '4', "ok", Some("5 * * * *"))],
                later,
            )
            .await
            .expect_err("the SDK does not configure a managed monitor");
        assert!(
            matches!(error, CronMonitorError::StoredConfiguration { monitor_id } if monitor_id == managed),
            "{error:?}"
        );
        assert_eq!(stored(sdk).await, undecodable, "left as stored");
        assert_eq!(stored(managed).await, undecodable, "left as stored");

        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![sdk_check_in("sdk-job", '5', "ok", Some("5 * * * *"))],
                later,
            )
            .await
            .expect("a check-in carrying a configuration is stored");
        let repaired = stored(sdk).await;
        assert_eq!(repaired["schedule"]["value"], "5 * * * *");
        assert_eq!(repaired["max_runtime"], 5);
        let monitor = service
            .list(project.id, 100, 0)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.id == sdk)
            .unwrap();
        assert_eq!(
            monitor.next_expected_at,
            DateTime::parse_from_rfc3339("2026-10-19T02:05:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        let runs = service.runs(project.id, sdk, 100, 0).await.unwrap();
        assert_eq!(runs.iter().filter(|run| run.status == "ok").count(), 2);
    }

    /// One monitor whose stored schedule no longer parses (a trailing comma
    /// saved before croner 5.0.2) is skipped by missed-run detection, with
    /// its stored configuration untouched, while every other monitor in the
    /// batch still has its missed run recorded. Before, its error rolled
    /// back the whole batch on every tick.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unparsable_stored_schedule_does_not_fail_the_batch() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Cron DB integration unavailable: {e}");
                return;
            }
            Err(e) => panic!("Cron DB setup failed: {e}"),
        };
        let project = temps_entities::projects::ActiveModel {
            name: Set("Synthetic monitors".into()),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.connection())
        .await
        .unwrap();
        let service = CronMonitorService::new(db.connection_arc());
        let now = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let check_in = |slug: &str, id: char| MonitorCheckIn {
            id: id.to_string().repeat(32),
            slug: slug.into(),
            status: "ok".into(),
            duration: None,
            config: Some(
                serde_json::from_value(serde_json::json!({
                    "schedule": {"type": "crontab", "value": "5 * * * *"}
                }))
                .unwrap(),
            ),
            release: None,
            environment: None,
            trace_id: None,
            span_id: None,
        };
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![
                    check_in("before-job", '1'),
                    check_in("stale-job", '2'),
                    check_in("after-job", '3'),
                ],
                now,
            )
            .await
            .unwrap();
        let monitors = service.list(project.id, 100, 0).await.unwrap();
        let id_of = |slug: &str| {
            monitors
                .iter()
                .find(|monitor| monitor.slug == slug)
                .map(|monitor| monitor.id)
                .unwrap()
        };
        let stale = id_of("stale-job");
        // What an earlier croner accepted and stored.
        let stale_config = serde_json::json!({
            "schedule": {"type": "crontab", "value": "5, * * * *"},
            "timezone": "UTC", "checkin_margin": 1, "max_runtime": 1440,
            "failure_issue_threshold": 1, "recovery_threshold": 1
        });
        db.connection()
            .execute(sql(
                "UPDATE cron_monitors SET config=$2 WHERE id=$1",
                vec![stale.into(), stale_config.clone().into()],
            ))
            .await
            .unwrap();

        let later = now + Duration::hours(2);
        assert_eq!(service.detect_due(later).await.unwrap(), 3);

        for slug in ["before-job", "after-job"] {
            let runs = service.runs(project.id, id_of(slug), 100, 0).await.unwrap();
            assert!(
                runs.iter().any(|run| run.status == "missed"),
                "{slug}: {:?}",
                runs.iter().map(|run| &run.status).collect::<Vec<_>>()
            );
        }
        let runs = service.runs(project.id, stale, 100, 0).await.unwrap();
        assert!(runs.iter().all(|run| run.status != "missed"), "{runs:?}");
        let row = db
            .connection()
            .query_one(sql(
                "SELECT config, next_check_at FROM cron_monitors WHERE id=$1",
                vec![stale.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.try_get::<serde_json::Value>("", "config").unwrap(),
            stale_config,
            "the stored configuration is not rewritten"
        );
        assert_eq!(
            row.try_get::<DateTime<Utc>>("", "next_check_at").unwrap(),
            later + Duration::minutes(UNEVALUABLE_MONITOR_RETRY_MINUTES),
            "looked at again later, not every tick"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persisted_check_ins_deadlines_retries_thresholds_and_ownership() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Cron DB integration unavailable: {e}");
                return;
            }
            Err(e) => panic!("Cron DB setup failed: {e}"),
        };
        let project = temps_entities::projects::ActiveModel {
            name: Set("Synthetic monitor".into()),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.connection())
        .await
        .unwrap();
        let service = Arc::new(CronMonitorService::new(db.connection_arc()));
        let now = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let config:MonitorConfig=serde_json::from_value(serde_json::json!({"schedule":{"type":"interval","value":5,"unit":"minute"},"max_runtime":1,"failure_issue_threshold":2,"recovery_threshold":2})).unwrap();
        let item = |id: &str, status: &str| MonitorCheckIn {
            id: id.into(),
            slug: "synthetic-job".into(),
            status: status.into(),
            duration: None,
            config: Some(config.clone()),
            release: Some("synthetic-release".into()),
            environment: Some("synthetic-env".into()),
            trace_id: Some("a".repeat(32)),
            span_id: Some("b".repeat(16)),
        };
        let first = item(&"1".repeat(32), "in_progress");
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let service = service.clone();
            let first = first.clone();
            tasks.spawn(async move {
                service
                    .ingest_at(project.id, None, None, vec![first], now)
                    .await
                    .unwrap()
            });
        }
        while let Some(task) = tasks.join_next().await {
            assert_eq!(task.unwrap(), 1);
        }
        let monitors = service.list(project.id, 100, 0).await.unwrap();
        assert_eq!(monitors.len(), 1);
        let id = monitors[0].id;
        assert_eq!(service.runs(project.id, id, 100, 0).await.unwrap().len(), 1);
        assert_eq!(
            service
                .detect_due(now + Duration::seconds(59))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            service
                .detect_due(now + Duration::minutes(1))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            service.runs(project.id, id, 100, 0).await.unwrap()[0].status,
            "timeout"
        );
        assert_eq!(
            service.list(project.id, 100, 0).await.unwrap()[0].status,
            "unknown"
        );
        // Late completion and retried starts cannot undo a timeout.
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![item(&"1".repeat(32), "ok"), first.clone()],
                now + Duration::minutes(2),
            )
            .await
            .unwrap();
        assert_eq!(
            service.runs(project.id, id, 100, 0).await.unwrap()[0].status,
            "timeout"
        );
        let mut detectors = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let service = service.clone();
            detectors.spawn(async move {
                service
                    .detect_due(now + Duration::minutes(6))
                    .await
                    .unwrap()
            });
        }
        let mut claimed = 0;
        while let Some(result) = detectors.join_next().await {
            claimed += result.unwrap();
        }
        assert_eq!(claimed, 1);
        let monitor = service.list(project.id, 100, 0).await.unwrap().remove(0);
        assert_eq!(monitor.status, "failing");
        assert_eq!(monitor.consecutive_failures, 2);
        let alarms = crate::AlarmService::new(
            db.connection_arc(),
            Arc::new(Notifications),
            Arc::new(Queue),
        );
        service.sync_alarms(&alarms).await.unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let (native_alarms, total) = alarms
            .list_alarms(Some(project.id), crate::AlarmFilters::default(), 1, 20)
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(
            native_alarms[0].metadata.as_ref().unwrap()["latest_run"]["status"],
            "missed"
        );
        assert_eq!(
            native_alarms[0].metadata.as_ref().unwrap()["monitor_slug"],
            "synthetic-job"
        );
        let active = db
            .connection()
            .query_one(sql(
                "SELECT count(*) AS n FROM alarms WHERE project_id=$1 AND status='firing'",
                vec![project.id.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            active.try_get::<i64>("", "n").unwrap(),
            1,
            "alarm publication is idempotent"
        );
        // Manual resolution is historical, not a permanent mute. A new failed
        // run after cooldown must create a new alarm; repeated syncs reuse it.
        let old_alarm = native_alarms[0].id;
        alarms
            .resolve_alarm(old_alarm, Some(project.id))
            .await
            .unwrap();
        db.connection()
            .execute(sql(
                "UPDATE alarms SET fired_at=NOW()-INTERVAL '6 minutes' WHERE id=$1",
                vec![old_alarm.into()],
            ))
            .await
            .unwrap();
        let failure = item(&"c".repeat(32), "error");
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![failure],
                now + Duration::minutes(6),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let replacement = service.list(project.id, 100, 0).await.unwrap()[0]
            .alarm_id
            .unwrap();
        assert_ne!(replacement, old_alarm);
        service.sync_alarms(&alarms).await.unwrap();
        assert_eq!(
            service.list(project.id, 100, 0).await.unwrap()[0].alarm_id,
            Some(replacement)
        );
        let runs = service.runs(project.id, id, 100, 0).await.unwrap();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].status, "error");
        assert!(runs.iter().any(|run| run.status == "missed"));
        let mut other = item(&"a".repeat(32), "error");
        other.slug = "synthetic-other-job".into();
        other.config.as_mut().unwrap().failure_issue_threshold = 1;
        other.config.as_mut().unwrap().recovery_threshold = 1;
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![other.clone()],
                now + Duration::minutes(6),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        let active = db
            .connection()
            .query_one(sql(
                "SELECT count(*) AS n FROM alarms WHERE project_id=$1 AND status='firing'",
                vec![project.id.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            active.try_get::<i64>("", "n").unwrap(),
            2,
            "each monitor has a separate native alarm cooldown"
        );
        other.id = "b".repeat(32);
        other.status = "ok".into();
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![other],
                now + Duration::minutes(6),
            )
            .await
            .unwrap();
        service.sync_alarms(&alarms).await.unwrap();
        // Native history cannot be queried through another project.
        assert!(service
            .runs(project.id + 1, id, 100, 0)
            .await
            .unwrap()
            .is_empty());
        assert!(service
            .ingest_at(project.id, Some(i32::MAX), None, vec![first], now)
            .await
            .is_err());
        for (key, expected) in [("2", "failing"), ("3", "ok")] {
            let success = item(&key.repeat(32), "ok");
            service
                .ingest_at(
                    project.id,
                    None,
                    None,
                    vec![success.clone(), success],
                    now + Duration::minutes(7),
                )
                .await
                .unwrap();
            assert_eq!(
                service.list(project.id, 100, 0).await.unwrap()[0].status,
                expected
            );
        }
        service.sync_alarms(&alarms).await.unwrap();
        let active = db
            .connection()
            .query_one(sql(
                "SELECT count(*) AS n FROM alarms WHERE project_id=$1 AND status='firing'",
                vec![project.id.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            active.try_get::<i64>("", "n").unwrap(),
            0,
            "recovery resolves the native alarm"
        );
        let mut unknown = item(&"4".repeat(32), "ok");
        unknown.slug = "synthetic-not-configured".into();
        unknown.config = None;
        let receipt = service
            .ingest_report_at(project.id, None, None, vec![unknown.clone()], now)
            .await
            .unwrap();
        assert_eq!(receipt.pending_configuration, 1);
        let unconfigured = service
            .list(project.id, 100, 0)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.slug == unknown.slug)
            .unwrap();
        assert_eq!(unconfigured.status, "unconfigured");
        assert!(unconfigured.config.is_null());
        unknown.status = "in_progress".into();
        unknown.config = Some(config.clone());
        let receipt = service
            .ingest_report_at(
                project.id,
                None,
                None,
                vec![unknown],
                now + Duration::seconds(1),
            )
            .await
            .unwrap();
        assert_eq!(receipt.pending_configuration, 0);
        let runs = service
            .runs(project.id, unconfigured.id, 100, 0)
            .await
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
        let before = service.runs(project.id, id, 100, 0).await.unwrap().len();
        // Admission fails on the second monitor; the earlier run/counter change
        // in this batch must roll back along with it.
        db.connection().execute(sql("INSERT INTO cron_monitors(project_id,slug,config,status,next_expected_at,next_check_at,last_check_in_at) SELECT $1,'synthetic-cap-'||n,'null'::jsonb,'unconfigured','9999-12-31','9999-12-31',$2 FROM generate_series(1,97) n",vec![project.id.into(),now.into()])).await.unwrap();
        let mut over_limit = item(&"5".repeat(32), "ok");
        over_limit.slug = "synthetic-over-limit".into();
        assert!(matches!(
            service
                .ingest_at(
                    project.id,
                    None,
                    None,
                    vec![item(&"5".repeat(32), "ok"), over_limit],
                    now
                )
                .await,
            Err(CronMonitorError::Limit)
        ));
        assert_eq!(
            service.runs(project.id, id, 100, 0).await.unwrap().len(),
            before,
            "batch rollback must remove earlier check-ins"
        );
        db.connection()
            .execute(sql(
                "DELETE FROM cron_monitors WHERE project_id=$1 AND slug LIKE 'synthetic-cap-%'",
                vec![project.id.into()],
            ))
            .await
            .unwrap();
        // Deadline enforcement also runs during ingestion between worker ticks.
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![item(&"7".repeat(32), "in_progress")],
                now + Duration::minutes(8),
            )
            .await
            .unwrap();
        db.connection().execute(sql("INSERT INTO cron_monitor_runs(monitor_id,check_in_id,status,started_at,deadline_at) SELECT $1,lpad(to_hex(n),32,'0'),'in_progress',$2,$3 FROM generate_series(1,100) n",vec![id.into(),(now+Duration::minutes(8)).into(),(now+Duration::seconds(510)).into()])).await.unwrap();
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![item(&"7".repeat(32), "ok")],
                now + Duration::minutes(9),
            )
            .await
            .unwrap();
        assert_eq!(
            service
                .runs(project.id, id, 100, 100)
                .await
                .unwrap()
                .iter()
                .find(|run| run.check_in_id == "7".repeat(32))
                .unwrap()
                .status,
            "timeout"
        );

        let mut backlog = item(&"a".repeat(32), "ok");
        backlog.slug = "synthetic-backlog".into();
        backlog.config = None;
        service
            .ingest_at(project.id, None, None, vec![backlog.clone()], now)
            .await
            .unwrap();
        let backlog_id = service
            .list(project.id, 100, 0)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.slug == backlog.slug)
            .unwrap()
            .id;
        db.connection().execute(sql("INSERT INTO cron_monitor_runs(monitor_id,check_in_id,status,started_at) SELECT $1,lpad(to_hex(n),32,'0'),'in_progress',$2 FROM generate_series(1,101) n",vec![backlog_id.into(),now.into()])).await.unwrap();
        backlog.id = "b".repeat(32);
        backlog.status = "in_progress".into();
        service
            .ingest_at(project.id, None, None, vec![backlog.clone()], now)
            .await
            .unwrap();
        backlog.status = "ok".into();
        backlog.config = Some(config.clone());
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![backlog],
                now + Duration::minutes(2),
            )
            .await
            .unwrap();
        assert_eq!(
            service.runs(project.id, backlog_id, 1, 0).await.unwrap()[0].status,
            "timeout",
            "a completion beyond the initialization page still enforces its runtime"
        );
        // A terminal arriving before its start also stays terminal.
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![
                    item(&"6".repeat(32), "error"),
                    item(&"6".repeat(32), "in_progress"),
                ],
                now,
            )
            .await
            .unwrap();
        assert_eq!(
            service.runs(project.id, id, 100, 0).await.unwrap()[0].status,
            "error"
        );
    }
}
