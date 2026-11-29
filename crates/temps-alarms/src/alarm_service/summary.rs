// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Active-alarm counts for the dashboard widget and `temps alarms summary`.
//!
//! Counts only open alarms (firing or acknowledged), optionally restricted to
//! those that fired since a cut-off, and splits them by age so a long-stale
//! backlog is distinguishable from problems that started today.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Statement, Value};
use serde::{Deserialize, Serialize};

use super::{AlarmError, AlarmService, AlarmSeverity, AlarmStatus};

/// Open alarms by how long ago they fired. The buckets are disjoint and add
/// up to [`AlarmSummary::total_active`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlarmAgeBuckets {
    /// Fired less than 24 hours ago.
    pub last_24h: u32,
    /// Fired between 24 hours and 7 days ago.
    pub from_1d_to_7d: u32,
    /// Fired 7 days ago or earlier.
    pub older_than_7d: u32,
}

/// Summary counts for dashboard widget
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AlarmSummary {
    pub total_active: u32,
    pub firing: u32,
    pub acknowledged: u32,
    pub critical: u32,
    pub warning: u32,
    pub by_type: HashMap<String, u32>,
    /// Open alarms split by age.
    pub by_age: AlarmAgeBuckets,
    /// The cut-off the counts were restricted to, when one was requested.
    pub since: Option<DateTime<Utc>>,
}

/// `WHERE` clause shared by both aggregation queries: the project (or system)
/// scope, open alarms only, and the optional `since` cut-off. Placeholders
/// start at `$first`.
fn open_alarms_scope(
    project_id: Option<i32>,
    since: Option<DateTime<Utc>>,
    first: usize,
) -> (String, Vec<Value>) {
    let mut values: Vec<Value> = Vec::new();
    let mut clauses = vec!["status <> 'resolved'".to_string()];
    match project_id {
        Some(id) => {
            values.push(id.into());
            clauses.push(format!("project_id = ${}", first + values.len() - 1));
        }
        None => clauses.push("project_id IS NULL".to_string()),
    }
    if let Some(since) = since {
        values.push(since.into());
        clauses.push(format!("fired_at >= ${}", first + values.len() - 1));
    }
    (clauses.join(" AND "), values)
}

fn read_count(row: &QueryResult, column: &str) -> Result<u32, AlarmError> {
    let count: i64 = row.try_get("", column).map_err(|e| AlarmError::Database {
        operation: format!("read alarm summary column {column}"),
        reason: e.to_string(),
    })?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

fn read_text(row: &QueryResult, column: &str) -> Result<String, AlarmError> {
    row.try_get("", column).map_err(|e| AlarmError::Database {
        operation: format!("read alarm summary column {column}"),
        reason: e.to_string(),
    })
}

impl AlarmService {
    /// Get open alarm counts for a project (dashboard summary widget, CLI).
    ///
    /// `project_id: None` summarizes host/control-plane-wide (system) alarms.
    /// `since` restricts every count to alarms that fired at or after it.
    /// Two aggregating queries (`GROUP BY status, severity` with the age
    /// buckets as `FILTER`ed counts, then `GROUP BY alarm_type`), never a
    /// row load.
    pub async fn get_alarm_summary(
        &self,
        project_id: Option<i32>,
        since: Option<DateTime<Utc>>,
    ) -> Result<AlarmSummary, AlarmError> {
        self.get_alarm_summary_at(project_id, since, Utc::now())
            .await
    }

    async fn get_alarm_summary_at(
        &self,
        project_id: Option<i32>,
        since: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<AlarmSummary, AlarmError> {
        let day_ago = now - Duration::hours(24);
        let week_ago = now - Duration::days(7);

        let (scope, scope_values) = open_alarms_scope(project_id, since, 3);
        let mut values: Vec<Value> = vec![day_ago.into(), week_ago.into()];
        values.extend(scope_values);
        let status_severity_sql = format!(
            "SELECT status, severity, COUNT(*)::bigint AS cnt, \
                    COUNT(*) FILTER (WHERE fired_at >= $1)::bigint AS last_24h, \
                    COUNT(*) FILTER (WHERE fired_at < $1 AND fired_at >= $2)::bigint AS from_1d_to_7d, \
                    COUNT(*) FILTER (WHERE fired_at < $2)::bigint AS older_than_7d \
             FROM alarms WHERE {scope} \
             GROUP BY status, severity"
        );
        let status_rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                status_severity_sql,
                values,
            ))
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!(
                    "aggregate alarm summary by status/severity for project {project_id:?}"
                ),
                reason: e.to_string(),
            })?;

        let (scope, values) = open_alarms_scope(project_id, since, 1);
        let type_sql = format!(
            "SELECT alarm_type, COUNT(*)::bigint AS cnt FROM alarms WHERE {scope} \
             GROUP BY alarm_type"
        );
        let type_rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                type_sql,
                values,
            ))
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("aggregate alarm summary by type for project {project_id:?}"),
                reason: e.to_string(),
            })?;

        let mut summary = AlarmSummary {
            since,
            ..Default::default()
        };
        for row in status_rows {
            let status = read_text(&row, "status")?;
            let severity = read_text(&row, "severity")?;
            let count = read_count(&row, "cnt")?;

            if status == AlarmStatus::Firing.as_str() {
                summary.firing += count;
            } else if status == AlarmStatus::Acknowledged.as_str() {
                summary.acknowledged += count;
            }
            if severity == AlarmSeverity::Critical.as_str() {
                summary.critical += count;
            } else if severity == AlarmSeverity::Warning.as_str() {
                summary.warning += count;
            }
            summary.by_age.last_24h += read_count(&row, "last_24h")?;
            summary.by_age.from_1d_to_7d += read_count(&row, "from_1d_to_7d")?;
            summary.by_age.older_than_7d += read_count(&row, "older_than_7d")?;
        }
        summary.total_active = summary.firing + summary.acknowledged;

        for row in type_rows {
            let alarm_type = read_text(&row, "alarm_type")?;
            summary.by_type.insert(alarm_type, read_count(&row, "cnt")?);
        }

        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::alarm_db;
    use super::*;
    use sea_orm::MockDatabase;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn status_row(status: &str, severity: &str, counts: [i64; 4]) -> BTreeMap<&'static str, Value> {
        maplit::btreemap! {
            "status" => Value::String(Some(Box::new(status.to_string()))),
            "severity" => Value::String(Some(Box::new(severity.to_string()))),
            "cnt" => Value::BigInt(Some(counts[0])),
            "last_24h" => Value::BigInt(Some(counts[1])),
            "from_1d_to_7d" => Value::BigInt(Some(counts[2])),
            "older_than_7d" => Value::BigInt(Some(counts[3])),
        }
    }

    fn type_row(alarm_type: &str, count: i64) -> BTreeMap<&'static str, Value> {
        maplit::btreemap! {
            "alarm_type" => Value::String(Some(Box::new(alarm_type.to_string()))),
            "cnt" => Value::BigInt(Some(count)),
        }
    }

    fn mock_service(db: sea_orm::DatabaseConnection) -> AlarmService {
        AlarmService::new(
            Arc::new(db),
            Arc::new(super::super::test_support::RecordingNotifications::default()),
            Arc::new(super::super::test_support::RecordingJobs::default()),
        )
    }

    #[test]
    fn scope_binds_project_and_since_after_the_age_parameters() {
        let since = Utc::now();
        let (sql, values) = open_alarms_scope(Some(4), Some(since), 3);
        assert_eq!(
            sql,
            "status <> 'resolved' AND project_id = $3 AND fired_at >= $4"
        );
        assert_eq!(values.len(), 2);

        let (sql, values) = open_alarms_scope(None, None, 1);
        assert_eq!(sql, "status <> 'resolved' AND project_id IS NULL");
        assert!(values.is_empty());
    }

    #[tokio::test]
    async fn summary_adds_up_status_severity_type_and_age() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                status_row("firing", "warning", [1, 1, 0, 0]),
                status_row("firing", "critical", [2, 0, 1, 1]),
                status_row("acknowledged", "warning", [1, 0, 0, 1]),
            ]])
            .append_query_results(vec![vec![
                type_row("outage", 2),
                type_row("container_restart", 1),
                type_row("high_cpu", 1),
            ]])
            .into_connection();

        let summary = mock_service(db)
            .get_alarm_summary(Some(1), None)
            .await
            .unwrap();
        assert_eq!(summary.firing, 3);
        assert_eq!(summary.acknowledged, 1);
        assert_eq!(summary.total_active, 4);
        assert_eq!(summary.critical, 2);
        assert_eq!(summary.warning, 2);
        assert_eq!(summary.by_type.get("outage"), Some(&2));
        assert_eq!(summary.by_type.get("container_restart"), Some(&1));
        assert_eq!(
            summary.by_age,
            AlarmAgeBuckets {
                last_24h: 1,
                from_1d_to_7d: 1,
                older_than_7d: 2,
            }
        );
        assert_eq!(summary.since, None);
    }

    #[tokio::test]
    async fn empty_summary_is_all_zero() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<BTreeMap<&str, Value>>::new()])
            .append_query_results(vec![Vec::<BTreeMap<&str, Value>>::new()])
            .into_connection();

        let summary = mock_service(db)
            .get_alarm_summary(Some(1), None)
            .await
            .unwrap();
        assert_eq!(summary.total_active, 0);
        assert_eq!(summary.by_age, AlarmAgeBuckets::default());
        assert!(summary.by_type.is_empty());
    }

    #[tokio::test]
    async fn a_failed_aggregation_names_the_project() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![sea_orm::DbErr::Custom("connection reset".into())])
            .into_connection();

        let error = mock_service(db)
            .get_alarm_summary(Some(9), None)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("Some(9)"), "{message}");
        assert!(message.contains("connection reset"), "{message}");
    }

    #[tokio::test]
    async fn age_buckets_and_since_window_against_a_real_database() {
        let Some(fx) = alarm_db("age_buckets_and_since_window_against_a_real_database").await
        else {
            return;
        };
        let now = Utc::now();
        fx.alarm(
            None,
            "container_restart",
            "firing",
            now - Duration::hours(2),
        )
        .await;
        fx.alarm(
            None,
            "container_restart",
            "acknowledged",
            now - Duration::days(3),
        )
        .await;
        fx.alarm(
            None,
            "container_oom_killed",
            "firing",
            now - Duration::days(30),
        )
        .await;
        fx.alarm(
            None,
            "container_oom_killed",
            "firing",
            now - Duration::days(40),
        )
        .await;
        // Resolved alarms never count, however recent.
        fx.alarm(None, "outage", "resolved", now - Duration::minutes(5))
            .await;

        let all = fx
            .service
            .get_alarm_summary_at(Some(fx.project_id), None, now)
            .await
            .unwrap();
        assert_eq!(all.total_active, 4);
        assert_eq!(
            all.by_age,
            AlarmAgeBuckets {
                last_24h: 1,
                from_1d_to_7d: 1,
                older_than_7d: 2,
            }
        );
        assert_eq!(all.by_type.get("container_oom_killed"), Some(&2));
        assert_eq!(all.by_type.get("outage"), None);

        let since = now - Duration::days(7);
        let recent = fx
            .service
            .get_alarm_summary_at(Some(fx.project_id), Some(since), now)
            .await
            .unwrap();
        assert_eq!(recent.total_active, 2, "the 30/40-day backlog is excluded");
        assert_eq!(recent.firing, 1);
        assert_eq!(recent.acknowledged, 1);
        assert_eq!(recent.by_age.older_than_7d, 0);
        assert_eq!(recent.by_type.get("container_oom_killed"), None);
        assert_eq!(recent.since, Some(since));

        // System scope does not see project alarms.
        let system = fx
            .service
            .get_alarm_summary_at(None, None, now)
            .await
            .unwrap();
        assert_eq!(system.total_active, 0);
    }
}
