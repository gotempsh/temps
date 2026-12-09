// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Visitors and conversions per window, for metric alert rules (ADR-126 D5).
//!
//! Registered as `temps_core::analytics_series::AnalyticsSeriesSource`; the
//! alert evaluator in `temps-otel` reaches it through the plugin registry.
//! Visitors go through the `AnalyticsEvents` trait, so the series is the
//! same on PostgreSQL and ClickHouse; conversions match goals at read time
//! over PostgreSQL `events`, as every goal report does (ADR-109 D2).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics_events::services::{
    AnalyticsEvents, AnalyticsScope, TimeRange, UniqueCountsSpec, VisitorBucketsSpec,
};
use temps_analytics_funnels::goals::{
    goal_condition_sql, AnalyticsGoal, AnalyticsGoalService, CONVERSION_TRAFFIC,
};
use temps_core::analytics_series::{
    AnalyticsSeriesError, AnalyticsSeriesKind, AnalyticsSeriesScope, AnalyticsSeriesSource,
    ANALYTICS_BASELINE_MAX_BUCKETS,
};

use crate::common::{statement, Binds};

pub struct AnalyticsSeriesProvider {
    db: Arc<DatabaseConnection>,
    goals: Arc<AnalyticsGoalService>,
    events: Arc<dyn AnalyticsEvents>,
}

#[derive(Debug, FromQueryResult)]
struct CountRow {
    count: i64,
}

#[derive(Debug, FromQueryResult)]
struct BucketRow {
    bucket: i64,
    count: i64,
}

/// Every whole bucket inside `[start, end)`, aligned to the epoch, with the
/// counts found and zero elsewhere. A partial bucket at either edge is left
/// out: it would read as a dip in any baseline.
pub fn fill_buckets(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    bucket_secs: i64,
    found: impl IntoIterator<Item = (i64, i64)>,
) -> Vec<(DateTime<Utc>, f64)> {
    let found: BTreeMap<i64, i64> = found.into_iter().collect();
    let first = (start.timestamp() + bucket_secs - 1).div_euclid(bucket_secs) * bucket_secs;
    let mut out = Vec::new();
    let mut at = first;
    while at + bucket_secs <= end.timestamp() {
        if let Some(time) = DateTime::<Utc>::from_timestamp(at, 0) {
            out.push((time, found.get(&at).copied().unwrap_or(0) as f64));
        }
        at += bucket_secs;
    }
    out
}

impl AnalyticsSeriesProvider {
    pub fn new(
        db: Arc<DatabaseConnection>,
        goals: Arc<AnalyticsGoalService>,
        events: Arc<dyn AnalyticsEvents>,
    ) -> Self {
        Self { db, goals, events }
    }

    async fn goal(
        &self,
        project_id: i32,
        goal_id: Option<i32>,
    ) -> Result<AnalyticsGoal, AnalyticsSeriesError> {
        let goal_id = goal_id.ok_or(AnalyticsSeriesError::GoalRequired { project_id })?;
        let goals = self
            .goals
            .all(project_id)
            .await
            .map_err(|e| AnalyticsSeriesError::Query {
                project_id,
                series: "conversions",
                reason: e.to_string(),
            })?;
        goals
            .into_iter()
            .find(|g| g.id == goal_id)
            .ok_or(AnalyticsSeriesError::GoalNotFound {
                project_id,
                goal_id,
            })
    }

    fn query_error(
        project_id: i32,
        series: AnalyticsSeriesKind,
    ) -> impl Fn(sea_orm::DbErr) -> AnalyticsSeriesError {
        move |e| AnalyticsSeriesError::Query {
            project_id,
            series: series.as_str(),
            reason: e.to_string(),
        }
    }

    /// `FROM events e WHERE <conversion of goal in window>` with its binds,
    /// limited to one environment when given.
    fn conversion_scope(
        project_id: i32,
        environment_id: Option<i32>,
        goal: &AnalyticsGoal,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        binds: &mut Binds,
    ) -> Result<String, AnalyticsSeriesError> {
        let p = binds.push(project_id);
        let s = binds.push(start);
        let e = binds.push(end);
        let environment = match environment_id {
            Some(id) => format!(" AND e.environment_id = {}", binds.push(id)),
            None => String::new(),
        };
        let matched = goal_condition_sql(goal, binds.next_index()).ok_or(
            AnalyticsSeriesError::Unavailable {
                reason: format!(
                    "goal {} of project {project_id} cannot be matched safely",
                    goal.id
                ),
            },
        )?;
        binds.extend(matched.values);
        Ok(format!(
            "FROM events e WHERE e.project_id = {p}{environment} AND e.timestamp >= {s} AND e.timestamp < {e} \
               AND e.visitor_id IS NOT NULL AND {CONVERSION_TRAFFIC} AND ({})",
            matched.condition
        ))
    }
}

#[async_trait]
impl AnalyticsSeriesSource for AnalyticsSeriesProvider {
    async fn value(
        &self,
        AnalyticsSeriesScope {
            project_id,
            environment_id,
        }: AnalyticsSeriesScope,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<f64, AnalyticsSeriesError> {
        match series {
            AnalyticsSeriesKind::Visitors => {
                let response = self
                    .events
                    .query_unique_counts(UniqueCountsSpec {
                        range: TimeRange { start, end },
                        scope: AnalyticsScope::project(project_id).with_environment(environment_id),
                        metric: "visitors".into(),
                    })
                    .await
                    .map_err(|e| AnalyticsSeriesError::Query {
                        project_id,
                        series: series.as_str(),
                        reason: e.to_string(),
                    })?;
                Ok(response.count as f64)
            }
            AnalyticsSeriesKind::Conversions => {
                let goal = self.goal(project_id, goal_id).await?;
                let mut b = Binds::default();
                let scope =
                    Self::conversion_scope(project_id, environment_id, &goal, start, end, &mut b)?;
                let sql = format!("SELECT COUNT(DISTINCT e.visitor_id)::bigint AS count {scope}");
                let row = CountRow::find_by_statement(statement(sql, b))
                    .one(self.db.as_ref())
                    .await
                    .map_err(Self::query_error(project_id, series))?;
                Ok(row.map_or(0.0, |r| r.count as f64))
            }
        }
    }

    async fn buckets(
        &self,
        AnalyticsSeriesScope {
            project_id,
            environment_id,
        }: AnalyticsSeriesScope,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        bucket_secs: i64,
    ) -> Result<Vec<(DateTime<Utc>, f64)>, AnalyticsSeriesError> {
        if bucket_secs <= 0 || end <= start {
            return Ok(Vec::new());
        }
        let span = (end - start).num_seconds();
        if span / bucket_secs > ANALYTICS_BASELINE_MAX_BUCKETS {
            return Err(AnalyticsSeriesError::Unavailable {
                reason: format!(
                    "a baseline of {} buckets of {bucket_secs}s is longer than the {ANALYTICS_BASELINE_MAX_BUCKETS} allowed",
                    span / bucket_secs
                ),
            });
        }
        let found: Vec<(i64, i64)> = match series {
            AnalyticsSeriesKind::Visitors => self
                .events
                .query_visitor_buckets(VisitorBucketsSpec {
                    range: TimeRange { start, end },
                    scope: AnalyticsScope::project(project_id).with_environment(environment_id),
                    bucket_secs,
                })
                .await
                .map_err(|e| AnalyticsSeriesError::Query {
                    project_id,
                    series: series.as_str(),
                    reason: e.to_string(),
                })?
                .into_iter()
                .map(|b| (b.bucket_start_secs, b.visitors))
                .collect(),
            AnalyticsSeriesKind::Conversions => {
                let goal = self.goal(project_id, goal_id).await?;
                let mut b = Binds::default();
                let scope =
                    Self::conversion_scope(project_id, environment_id, &goal, start, end, &mut b)?;
                let secs = b.push(bucket_secs);
                // Bucket in a subquery, multiply back outside it.
                let sql = format!(
                    "SELECT k * {secs} AS bucket, count FROM ( \
                         SELECT floor(extract(epoch FROM e.timestamp) / {secs})::bigint AS k, \
                                COUNT(DISTINCT e.visitor_id)::bigint AS count {scope} GROUP BY 1 \
                     ) s ORDER BY 1"
                );
                BucketRow::find_by_statement(statement(sql, b))
                    .all(self.db.as_ref())
                    .await
                    .map_err(Self::query_error(project_id, series))?
                    .into_iter()
                    .map(|r| (r.bucket, r.count))
                    .collect()
            }
        };
        Ok(fill_buckets(start, end, bucket_secs, found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_buckets_are_zero_and_partial_buckets_are_left_out() {
        let start = DateTime::<Utc>::from_timestamp(10_000, 0).unwrap();
        let end = DateTime::<Utc>::from_timestamp(16_300, 0).unwrap();
        let filled = fill_buckets(start, end, 1_800, [(12_600, 4)]);
        let starts: Vec<i64> = filled.iter().map(|(t, _)| t.timestamp()).collect();
        // [9000, 10800) starts before `start`; [16200, 18000) ends after `end`.
        assert_eq!(starts, vec![10_800, 12_600, 14_400]);
        assert_eq!(
            filled.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
            vec![0.0, 4.0, 0.0]
        );
        assert!(fill_buckets(start, start, 1_800, []).is_empty());
    }
}
