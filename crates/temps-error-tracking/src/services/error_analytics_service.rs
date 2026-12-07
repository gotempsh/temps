// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, DatabaseBackend, DatabaseConnection, EntityTrait, FromQueryResult, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Statement,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::UtcDateTime;
use temps_entities::{error_events, error_groups};

use super::types::{ErrorGroupDomain, ErrorGroupStats, ErrorTimeSeriesPoint, ErrorTrackingError};

/// Widest bucket a time series accepts: ten years, far past any chart. Also what keeps
/// a bucket that passes the size check readable by `normalize_bucket_interval`, whose
/// fallback to one hour would otherwise return far more points than were checked, and
/// PostgreSQL from refusing an interval it can't represent.
const MAX_BUCKET_SECS: i64 = 10 * 365 * 86_400;

/// Widest range a time series accepts: a year of one project's events. The point limit
/// bounds what comes back, not what's read: a wide enough bucket would otherwise let
/// the query aggregate every event the project has ever had.
const MAX_SERIES_SPAN_DAYS: i64 = 366;

/// Service for error analytics, statistics, and time series data
pub struct ErrorAnalyticsService {
    db: Arc<DatabaseConnection>,
}

/// Error dashboard statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorDashboardStats {
    // Total errors count
    pub total_errors: i64,
    pub total_errors_previous_period: i64,
    pub total_errors_change_percent: f64,

    // Error groups (unique error signatures)
    pub error_groups: i64,
    pub error_groups_previous_period: i64,

    // Error rate
    pub error_rate: f64,     // Percentage of requests with errors
    pub total_requests: i64, // Total requests in period (if available)

    // Time period info
    pub start_time: UtcDateTime,
    pub end_time: UtcDateTime,
    pub comparison_start_time: Option<UtcDateTime>,
    pub comparison_end_time: Option<UtcDateTime>,
}

impl ErrorAnalyticsService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Get basic error statistics for a project
    pub async fn get_error_stats(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<ErrorGroupStats, ErrorTrackingError> {
        // Merged-away groups are counted through the group that survived
        // them, never twice (ADR 111, D1.2).
        let mut query = error_groups::Entity::find()
            .filter(error_groups::Column::ProjectId.eq(project_id))
            .filter(error_groups::Column::MergedIntoGroupId.is_null());

        if let Some(env_id) = environment_id {
            query = query.filter(error_groups::Column::EnvironmentId.eq(env_id));
        }

        let groups = query.all(self.db.as_ref()).await?;

        let total = groups.len() as i64;
        let unresolved = groups.iter().filter(|g| g.status == "unresolved").count() as i64;
        let resolved = groups.iter().filter(|g| g.status == "resolved").count() as i64;
        let ignored = groups.iter().filter(|g| g.status == "ignored").count() as i64;

        Ok(ErrorGroupStats {
            total_groups: total,
            unresolved_groups: unresolved,
            resolved_groups: resolved,
            ignored_groups: ignored,
        })
    }

    /// Get error time series data with gap filling.
    ///
    /// Uses TimescaleDB's `time_bucket_gapfill` to return all buckets between `start_time` and
    /// `end_time`, filling missing buckets with 0 counts.  When `environment_id` is supplied it
    /// is AND-combined with `project_id` so callers cannot read cross-project data by providing
    /// an environment that belongs to a different project.
    pub async fn get_error_time_series(
        &self,
        project_id: i32,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket: &str, // e.g., "1h", "15m", "1d", "1 hour", "30 minutes"
        environment_id: Option<i32>,
    ) -> Result<Vec<ErrorTimeSeriesPoint>, ErrorTrackingError> {
        // Checked as sent: normalizing turns what it can't read into `1 hour`, which
        // would answer a request for something else.
        temps_core::time_window::check_series_points(start_time, end_time, bucket).map_err(
            |e| {
                ErrorTrackingError::Validation(format!(
                    "Error time series for project {project_id}: {e}"
                ))
            },
        )?;
        let span_days = (end_time - start_time).num_days();
        if span_days > MAX_SERIES_SPAN_DAYS {
            return Err(ErrorTrackingError::Validation(format!(
                "Error time series for project {project_id}: range spans {span_days} days, more \
                 than the maximum of {MAX_SERIES_SPAN_DAYS}. Request older data a year at a time"
            )));
        }
        if temps_core::time_window::interval_secs(bucket).is_some_and(|secs| secs > MAX_BUCKET_SECS)
        {
            return Err(ErrorTrackingError::Validation(format!(
                "Error time series for project {project_id}: bucket '{bucket}' is wider than the \
                 maximum of {MAX_BUCKET_SECS} seconds"
            )));
        }
        // Normalize bucket format to PostgreSQL interval format
        let interval = Self::normalize_bucket_interval(bucket);

        // Use time_bucket_gapfill to fill missing time buckets with 0 counts.
        // Note: time_bucket_gapfill requires subquery pattern to avoid "no top level" error.
        // The environment_id filter (when present) is always AND-combined with project_id.
        let results = if let Some(env_id) = environment_id {
            let sql = r#"
                SELECT
                    bucket::timestamptz as timestamp,
                    count
                FROM (
                    SELECT
                        time_bucket_gapfill($1::interval, timestamp, $2::timestamptz, $3::timestamptz) as bucket,
                        COALESCE(COUNT(*), 0) as count
                    FROM error_events
                    WHERE project_id = $4
                        AND timestamp >= $2::timestamptz
                        AND timestamp <= $3::timestamptz
                        AND environment_id = $5
                    GROUP BY bucket
                ) sub
                ORDER BY timestamp ASC
                "#;
            ErrorTimeSeriesPoint::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![
                    interval.into(),
                    start_time.into(),
                    end_time.into(),
                    project_id.into(),
                    env_id.into(),
                ],
            ))
            .all(self.db.as_ref())
            .await?
        } else {
            let sql = r#"
                SELECT
                    bucket::timestamptz as timestamp,
                    count
                FROM (
                    SELECT
                        time_bucket_gapfill($1::interval, timestamp, $2::timestamptz, $3::timestamptz) as bucket,
                        COALESCE(COUNT(*), 0) as count
                    FROM error_events
                    WHERE project_id = $4
                        AND timestamp >= $2::timestamptz
                        AND timestamp <= $3::timestamptz
                    GROUP BY bucket
                ) sub
                ORDER BY timestamp ASC
                "#;
            ErrorTimeSeriesPoint::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![
                    interval.into(),
                    start_time.into(),
                    end_time.into(),
                    project_id.into(),
                ],
            ))
            .all(self.db.as_ref())
            .await?
        };

        Ok(results)
    }

    /// Normalize bucket interval to PostgreSQL interval format
    /// Accepts: "1h", "15m", "1d", "1 hour", "30 minutes", etc.
    fn normalize_bucket_interval(bucket: &str) -> String {
        // Trim whitespace first
        let bucket = bucket.trim();

        // Already in PostgreSQL interval format (e.g., "1 hour", "30 minutes")
        if bucket.contains(" ") {
            return bucket.to_string();
        }

        // Parse shorthand notation (e.g., "1h", "15m", "1d"), in the same units
        // `check_series_points` reads, so a bucket it accepted runs at that size.
        let bucket = bucket.to_lowercase();
        let unit_start = bucket
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(bucket.len());
        let (count, unit) = bucket.split_at(unit_start);
        let unit = match unit.trim_start() {
            "s" | "sec" | "secs" | "second" | "seconds" => Some("second"),
            "m" | "min" | "mins" | "minute" | "minutes" => Some("minute"),
            "h" | "hr" | "hrs" | "hour" | "hours" => Some("hour"),
            "d" | "day" | "days" => Some("day"),
            "w" | "week" | "weeks" => Some("week"),
            "mon" | "mons" | "month" | "months" => Some("month"),
            "y" | "year" | "years" => Some("year"),
            _ => None,
        };
        if let Some(unit) = unit {
            if count.is_empty() {
                return format!("1 {unit}");
            }
            if count.parse::<u32>().is_ok() {
                return format!("{count} {unit}");
            }
        }

        // Default to 1 hour if format is unrecognized
        "1 hour".to_string()
    }

    /// Get dashboard statistics
    pub async fn get_dashboard_stats(
        &self,
        project_id: i32,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        environment_id: Option<i32>,
        compare_to_previous: bool,
    ) -> Result<ErrorDashboardStats, ErrorTrackingError> {
        // Calculate previous period if comparison is requested
        let (comparison_start, comparison_end) = if compare_to_previous {
            let duration = end_time.signed_duration_since(start_time);
            let comparison_end_time = start_time - chrono::Duration::seconds(1);
            let comparison_start_time = comparison_end_time - duration;
            (Some(comparison_start_time), Some(comparison_end_time))
        } else {
            (None, None)
        };

        // Build base query
        let mut query = error_events::Entity::find()
            .filter(error_events::Column::ProjectId.eq(project_id))
            .filter(error_events::Column::Timestamp.gte(start_time))
            .filter(error_events::Column::Timestamp.lte(end_time));

        if let Some(env_id) = environment_id {
            query = query.filter(error_events::Column::EnvironmentId.eq(env_id));
        }

        // Get total errors count
        let total_errors = query.clone().count(self.db.as_ref()).await? as i64;

        // Get unique error groups
        #[derive(FromQueryResult)]
        struct GroupCount {
            count: i64,
        }

        let groups_sql = if let Some(_env_id) = environment_id {
            r#"
                SELECT COUNT(DISTINCT error_group_id) as count
                FROM error_events
                WHERE project_id = $1
                    AND timestamp >= $2
                    AND timestamp <= $3
                    AND environment_id = $4
                "#
            .to_string()
        } else {
            r#"
                SELECT COUNT(DISTINCT error_group_id) as count
                FROM error_events
                WHERE project_id = $1
                    AND timestamp >= $2
                    AND timestamp <= $3
                "#
            .to_string()
        };

        let group_count_result = if let Some(env_id) = environment_id {
            GroupCount::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                groups_sql,
                vec![
                    project_id.into(),
                    start_time.into(),
                    end_time.into(),
                    env_id.into(),
                ],
            ))
            .one(self.db.as_ref())
            .await?
        } else {
            GroupCount::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                groups_sql,
                vec![project_id.into(), start_time.into(), end_time.into()],
            ))
            .one(self.db.as_ref())
            .await?
        };

        let error_groups = group_count_result.map(|r| r.count).unwrap_or(0);

        // Get previous period stats if comparison is enabled
        let (total_errors_previous, error_groups_previous) =
            if let (Some(comp_start), Some(comp_end)) = (comparison_start, comparison_end) {
                let mut prev_query = error_events::Entity::find()
                    .filter(error_events::Column::ProjectId.eq(project_id))
                    .filter(error_events::Column::Timestamp.gte(comp_start))
                    .filter(error_events::Column::Timestamp.lte(comp_end));

                if let Some(env_id) = environment_id {
                    prev_query = prev_query.filter(error_events::Column::EnvironmentId.eq(env_id));
                }

                let prev_total = prev_query.count(self.db.as_ref()).await? as i64;

                // Get previous period error groups count
                let prev_groups_sql = if environment_id.is_some() {
                    r#"
                        SELECT COUNT(DISTINCT error_group_id) as count
                        FROM error_events
                        WHERE project_id = $1
                            AND timestamp >= $2
                            AND timestamp <= $3
                            AND environment_id = $4
                        "#
                    .to_string()
                } else {
                    r#"
                        SELECT COUNT(DISTINCT error_group_id) as count
                        FROM error_events
                        WHERE project_id = $1
                            AND timestamp >= $2
                            AND timestamp <= $3
                        "#
                    .to_string()
                };

                let prev_group_count_result = if let Some(env_id) = environment_id {
                    GroupCount::find_by_statement(Statement::from_sql_and_values(
                        DatabaseBackend::Postgres,
                        prev_groups_sql,
                        vec![
                            project_id.into(),
                            comp_start.into(),
                            comp_end.into(),
                            env_id.into(),
                        ],
                    ))
                    .one(self.db.as_ref())
                    .await?
                } else {
                    GroupCount::find_by_statement(Statement::from_sql_and_values(
                        DatabaseBackend::Postgres,
                        prev_groups_sql,
                        vec![project_id.into(), comp_start.into(), comp_end.into()],
                    ))
                    .one(self.db.as_ref())
                    .await?
                };

                let prev_groups = prev_group_count_result.map(|r| r.count).unwrap_or(0);

                (prev_total, prev_groups)
            } else {
                (0i64, 0i64)
            };

        // Calculate change percentage
        let total_errors_change_percent = if total_errors_previous > 0 {
            ((total_errors - total_errors_previous) as f64 / total_errors_previous as f64) * 100.0
        } else if total_errors > 0 {
            100.0
        } else {
            0.0
        };

        // Calculate total requests and error rate from proxy logs
        let total_requests_sql = if let Some(env_id) = environment_id {
            Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"
                    SELECT COUNT(*) as count
                    FROM proxy_logs
                    WHERE project_id = $1
                        AND environment_id = $2
                        AND timestamp >= $3
                        AND timestamp <= $4
                "#,
                vec![
                    project_id.into(),
                    env_id.into(),
                    start_time.into(),
                    end_time.into(),
                ],
            )
        } else {
            Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"
                    SELECT COUNT(*) as count
                    FROM proxy_logs
                    WHERE project_id = $1
                        AND timestamp >= $2
                        AND timestamp <= $3
                "#,
                vec![project_id.into(), start_time.into(), end_time.into()],
            )
        };

        let total_requests_result = GroupCount::find_by_statement(total_requests_sql)
            .one(self.db.as_ref())
            .await?;
        let total_requests = total_requests_result.map(|r| r.count).unwrap_or(0);

        // Calculate error rate (percentage of requests that resulted in 5xx errors)
        let error_rate = if total_requests > 0 {
            (total_errors as f64 / total_requests as f64) * 100.0
        } else {
            0.0
        };

        Ok(ErrorDashboardStats {
            total_errors,
            total_errors_previous_period: total_errors_previous,
            total_errors_change_percent,
            error_groups,
            error_groups_previous_period: error_groups_previous,
            error_rate,
            total_requests,
            start_time,
            end_time,
            comparison_start_time: comparison_start,
            comparison_end_time: comparison_end,
        })
    }

    /// List error groups with advanced filtering
    pub async fn list_error_groups_filtered(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        status_filter: Option<String>,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<ErrorGroupDomain>, ErrorTrackingError> {
        let limit = std::cmp::min(limit.unwrap_or(20), 100);

        // A group merged into another is listed through the survivor only.
        let mut query = error_groups::Entity::find()
            .filter(error_groups::Column::ProjectId.eq(project_id))
            .filter(error_groups::Column::MergedIntoGroupId.is_null());

        if let Some(env_id) = environment_id {
            query = query.filter(error_groups::Column::EnvironmentId.eq(env_id));
        }

        if let Some(status) = status_filter {
            query = query.filter(error_groups::Column::Status.eq(status));
        }

        if let Some(start) = start_time {
            query = query.filter(error_groups::Column::LastSeen.gte(start));
        }

        if let Some(end) = end_time {
            query = query.filter(error_groups::Column::LastSeen.lte(end));
        }

        query = query
            .order_by_desc(error_groups::Column::LastSeen)
            .limit(limit);

        let groups = query.all(self.db.as_ref()).await?;

        let mut domain: Vec<ErrorGroupDomain> = groups
            .into_iter()
            .map(|group| ErrorGroupDomain {
                ignore: super::types::GroupIgnoreState::from_group(&group),
                resolution: super::types::GroupResolutionState::from_group(&group),
                issue_type: group.issue_type.clone(),
                assignee: None,
                id: group.id,
                short_id_number: group.short_id_number,
                short_id: None,
                title: group.title,
                error_type: group.error_type,
                message_template: group.message_template,
                first_seen: group.first_seen,
                last_seen: group.last_seen,
                total_count: group.total_count,
                status: group.status,
                assigned_to: group.assigned_to,
                merged_into_group_id: group.merged_into_group_id,
                project_id: group.project_id,
                environment_id: group.environment_id,
                deployment_id: group.deployment_id,
                visitor_id: group.visitor_id,
                created_at: group.created_at,
                updated_at: group.updated_at,
                events_in_range: None,
                affected_users: None,
                deployment: None,
            })
            .collect();
        super::group_workflow::short_id::attach_short_ids(self.db.as_ref(), &mut domain).await?;
        super::group_workflow::auto_resolve::attach_auto_resolution(self.db.as_ref(), &mut domain)
            .await?;
        Ok(domain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_bucket_interval_shorthand() {
        // Test shorthand notation
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("1h"),
            "1 hour"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("2h"),
            "2 hour"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("15m"),
            "15 minute"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("30m"),
            "30 minute"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("1d"),
            "1 day"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("7d"),
            "7 day"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("1w"),
            "1 week"
        );
    }

    #[test]
    fn test_normalize_bucket_interval_postgresql_format() {
        // Test PostgreSQL interval format (should be returned as-is)
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("1 hour"),
            "1 hour"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("30 minutes"),
            "30 minutes"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("1 day"),
            "1 day"
        );
    }

    #[test]
    fn test_normalize_bucket_interval_case_insensitive() {
        // Test case insensitivity
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("1H"),
            "1 hour"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("15M"),
            "15 minute"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("1D"),
            "1 day"
        );
    }

    #[test]
    fn test_normalize_bucket_interval_whitespace() {
        // Test with whitespace
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("  1h  "),
            "1 hour"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval(" 15m "),
            "15 minute"
        );
    }

    /// Refused for what was asked, with no query run: `1s` used to be read as `1 hour`
    /// and answered with hourly data, and `-1h` the same.
    #[tokio::test]
    async fn time_series_checks_the_bucket_as_sent() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let service = ErrorAnalyticsService::new(std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ));
        let end = chrono::Utc::now();
        let start = end - chrono::Duration::hours(2);
        for bucket in [
            "1s",
            "-1h",
            "nonsense",
            "",
            "5000000000s",
            "4000000000 years",
            "9223372036854775807s",
        ] {
            let error = service
                .get_error_time_series(7, start, end, bucket, None)
                .await
                .expect_err(bucket);
            assert!(
                matches!(error, ErrorTrackingError::Validation(ref detail) if detail.contains("project 7")),
                "{bucket}: {error}"
            );
        }
    }

    /// A wide bucket passes the point limit whatever the range, so the range has a
    /// limit of its own: it decides how many events the query reads.
    #[tokio::test]
    async fn time_series_refuses_a_range_past_the_limit_whatever_the_bucket() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let service = ErrorAnalyticsService::new(std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .into_connection(),
        ));
        let end = chrono::Utc::now();
        let too_wide = end - chrono::Duration::days(MAX_SERIES_SPAN_DAYS + 1);
        let error = service
            .get_error_time_series(7, too_wide, end, "10y", None)
            .await
            .expect_err("wider than the limit");
        assert!(
            matches!(error, ErrorTrackingError::Validation(ref detail)
                if detail.contains("project 7") && detail.contains("367 days")),
            "{error}"
        );

        let widest = end - chrono::Duration::days(MAX_SERIES_SPAN_DAYS);
        service
            .get_error_time_series(7, widest, end, "1d", None)
            .await
            .expect("the limit itself is allowed");
    }

    #[test]
    fn test_normalize_bucket_interval_keeps_every_unit_the_size_check_accepts() {
        for (bucket, interval) in [
            ("30s", "30 second"),
            ("15min", "15 minute"),
            ("2hr", "2 hour"),
            ("1mon", "1 month"),
            ("1y", "1 year"),
            ("hour", "1 hour"),
            // Whitespace other than a space, which the size check skips too.
            ("1\tyear", "1 year"),
            ("15\nm", "15 minute"),
        ] {
            assert_eq!(
                ErrorAnalyticsService::normalize_bucket_interval(bucket),
                interval
            );
        }
    }

    /// The largest bucket allowed through has to come out of the normalizer as itself.
    #[test]
    fn every_bucket_within_the_maximum_keeps_its_size() {
        let widest = format!("{MAX_BUCKET_SECS}s");
        assert_eq!(
            temps_core::time_window::interval_secs(&widest),
            Some(MAX_BUCKET_SECS)
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval(&widest),
            format!("{MAX_BUCKET_SECS} second")
        );
    }

    #[test]
    fn test_normalize_bucket_interval_default() {
        // Test unrecognized format defaults to 1 hour
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval("invalid"),
            "1 hour"
        );
        assert_eq!(
            ErrorAnalyticsService::normalize_bucket_interval(""),
            "1 hour"
        );
    }
}
