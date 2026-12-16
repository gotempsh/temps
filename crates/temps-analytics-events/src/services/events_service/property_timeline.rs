// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Postgres property timeline: one column's values over time buckets.
//!
//! Grouped by referrer, it counts the same population as the referrer
//! breakdown: same-site referrers are dropped by the shared rule in
//! [`referrer_scope`], and the empty key is labelled "Direct" only when the
//! response is built.

use sea_orm::{DatabaseBackend, FromQueryResult, Statement};
use temps_core::{DBDateTime, UtcDateTime};

use super::{AnalyticsEventsService, EventsError};
use crate::services::referrer_scope;
use crate::types::{PropertyBreakdownFilters, PropertyTimelineItem, PropertyTimelineResponse};

/// What the timeline SQL depends on besides fixed allowlisted strings.
struct TimelineShape<'a> {
    group_by: &'a str,
    aggregation_level: &'a str,
    include_crawlers: bool,
    has_environment: bool,
    has_deployment: bool,
    has_event_name: bool,
    exclude_self_referrals: bool,
}

/// Build the timeline SQL. Parameters, in order: `$1` project, `$2`/`$3`
/// range, then environment, deployment and event name when present, then the
/// site hosts (`text[]`) when self-referrals are excluded, and the bucket
/// interval last. `group_by` comes from the allowlisted `PropertyColumn`.
fn timeline_sql(shape: &TimelineShape<'_>) -> String {
    let group_by_str = shape.group_by;
    // Determine aggregation
    let (agg_field, agg_distinct) = match shape.aggregation_level {
        "sessions" => ("session_id", "DISTINCT"),
        "visitors" => ("visitor_id", "DISTINCT"),
        _ => ("*", ""),
    };

    // Check if we need to join with ip_geolocations
    let is_geo_column = matches!(group_by_str, "country" | "region" | "city");
    let is_referrer_column = group_by_str == "referrer_hostname";
    let (from_clause, select_column) = if is_geo_column {
        (
            "events e LEFT JOIN ip_geolocations ig ON e.ip_geolocation_id = ig.id",
            format!("COALESCE(ig.{}, 'Unknown')", group_by_str),
        )
    } else if is_referrer_column {
        // Raw empty key, as in the breakdown; labelled "Direct" afterwards.
        (
            "events e",
            format!("COALESCE(NULLIF(e.{}, ''), '')", group_by_str),
        )
    } else {
        ("events e", format!("e.{}", group_by_str))
    };

    let mut conditions = vec!["e.project_id = $1".to_string()];
    conditions.push("e.timestamp >= $2".to_string());
    conditions.push("e.timestamp <= $3".to_string());
    // Exclude crawlers by default so this shares a denominator with the
    // headline counts from `get_unique_counts`, which filters them too.
    // Without it a "Bot" row appears in the device breakdown and every
    // percentage is computed over a larger population than the
    // visitor/page-view totals shown beside it. Callers that specifically
    // want bot traffic opt in, mirroring `include_crawlers` on the visitors
    // endpoint.
    if !shape.include_crawlers {
        conditions.push("e.is_crawler = false".to_string());
    }
    // When counting DISTINCT visitors/sessions, discard NULL keys up front.
    // `COUNT(DISTINCT x)` already ignores NULLs, so this changes no result —
    // it just prunes rows before the sort/hash. Note this query has no
    // HAVING clause, so unlike the breakdown the prune is not purely
    // cosmetic: a (bucket, value) group whose rows all carry a NULL key
    // used to emit count = 0 and now drops out entirely. That is the
    // correct shape for a chart — a bucket with no identified visitors is
    // absent rather than a spurious zero — but it IS a response change.
    if !agg_distinct.is_empty() {
        conditions.push(format!("e.{} IS NOT NULL", agg_field));
    }

    let mut param_idx = 4;
    if shape.has_environment {
        conditions.push(format!("e.environment_id = ${}", param_idx));
        param_idx += 1;
    }
    if shape.has_deployment {
        conditions.push(format!("e.deployment_id = ${}", param_idx));
        param_idx += 1;
    }
    if shape.has_event_name {
        conditions.push(format!(
            "COALESCE(e.event_name, e.event_type) = ${}",
            param_idx
        ));
        param_idx += 1;
    }
    if shape.exclude_self_referrals {
        conditions.push(referrer_scope::pg_exclude_self_referrals(param_idx));
        param_idx += 1;
    }

    // Pass bucket as a parameterized value ($N::interval) to prevent SQL injection
    let bucket_param_idx = param_idx;

    format!(
        r#"
            SELECT
                time_bucket(${}::interval, e.timestamp) as bucket,
                {} as value,
                COUNT({} e.{}) as count
            FROM {}
            WHERE {}
            GROUP BY bucket, {}
            ORDER BY bucket ASC, count DESC
            "#,
        bucket_param_idx,
        select_column,
        agg_distinct,
        agg_field,
        from_clause,
        conditions.join(" AND "),
        select_column
    )
}

impl AnalyticsEventsService {
    /// Get property timeline: group by column over time using TimescaleDB time_bucket
    /// Example: Channel distribution by hour, device types by day, etc.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_property_timeline(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        event_name: Option<String>,
        group_by_column: crate::types::PropertyColumn,
        aggregation_level: &str,
        bucket_size: Option<String>,
        include_crawlers: bool,
    ) -> Result<PropertyTimelineResponse, EventsError> {
        let group_by_str = group_by_column.as_str();

        // Auto-detect bucket size based on date range
        let duration_days = (end_date - start_date).num_days();
        let bucket = bucket_size.unwrap_or_else(|| {
            if duration_days <= 1 {
                "1 hour".to_string()
            } else if duration_days <= 7 {
                "1 day".to_string()
            } else if duration_days <= 60 {
                "1 week".to_string()
            } else {
                "1 month".to_string()
            }
        });

        // Same rule as the breakdown; a timeline takes no channel filter.
        let is_referrer_column = group_by_str == "referrer_hostname";
        let exclude_self_referrals = referrer_scope::excludes_self_referrals(
            is_referrer_column,
            &PropertyBreakdownFilters::default(),
        );
        let site_hosts = referrer_scope::load_site_hosts_if(
            exclude_self_referrals,
            self.db.as_ref(),
            project_id,
        )
        .await?;

        let sql_query = timeline_sql(&TimelineShape {
            group_by: group_by_str,
            aggregation_level,
            include_crawlers,
            has_environment: environment_id.is_some(),
            has_deployment: deployment_id.is_some(),
            has_event_name: event_name.is_some(),
            exclude_self_referrals,
        });

        #[derive(FromQueryResult)]
        struct TimelineResult {
            bucket: DBDateTime,
            value: String,
            count: i64,
        }

        let mut params: Vec<sea_orm::Value> =
            vec![project_id.into(), start_date.into(), end_date.into()];
        if let Some(env_id) = environment_id {
            params.push(env_id.into());
        }
        if let Some(dep_id) = deployment_id {
            params.push(dep_id.into());
        }
        if let Some(evt_name) = event_name {
            params.push(evt_name.into());
        }
        if exclude_self_referrals {
            params.push(site_hosts.into());
        }
        let bucket_size_response = bucket.clone();
        params.push(bucket.into());

        let results = TimelineResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql_query,
            params,
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(PropertyTimelineResponse {
            property: group_by_str.to_string(),
            bucket_size: bucket_size_response,
            items: results
                .into_iter()
                .map(|r| PropertyTimelineItem {
                    timestamp: r.bucket.to_rfc3339(),
                    value: referrer_scope::label_if_referrer(is_referrer_column, r.value),
                    count: r.count,
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(group_by: &str, exclude: bool, has_event_name: bool) -> TimelineShape<'_> {
        TimelineShape {
            group_by,
            aggregation_level: "events",
            include_crawlers: false,
            has_environment: true,
            has_deployment: false,
            has_event_name,
            exclude_self_referrals: exclude,
        }
    }

    /// The hosts array takes the slot after the optional filters and the
    /// bucket interval moves one up, matching the order params are pushed.
    #[test]
    fn referrer_timeline_binds_hosts_before_the_bucket() {
        let sql = timeline_sql(&shape("referrer_hostname", true, true));
        // $4 environment, $5 event name, $6 hosts, $7 bucket.
        assert!(
            sql.contains(&referrer_scope::pg_exclude_self_referrals(6)),
            "{sql}"
        );
        assert!(sql.contains("time_bucket($7::interval"), "{sql}");
        assert!(
            sql.contains("COALESCE(NULLIF(e.referrer_hostname, ''), '')"),
            "{sql}"
        );

        let without = timeline_sql(&shape("referrer_hostname", false, false));
        assert!(!without.contains("unnest("), "{without}");
        assert!(without.contains("time_bucket($5::interval"), "{without}");
    }

    #[test]
    fn other_columns_keep_their_sql() {
        let sql = timeline_sql(&shape("channel", false, false));
        assert!(sql.contains("e.channel as value"), "{sql}");
        assert!(!sql.contains("unnest("), "{sql}");
    }

    /// Same fixture as the ClickHouse test
    /// `ch_referrer_breakdown_drops_same_site_referrers`: the referrer
    /// timeline and breakdown count the same events.
    #[tokio::test]
    async fn referrer_timeline_drops_same_site_referrers_like_the_breakdown() {
        use crate::services::queries::{
            AnalyticsScope, PropertyBreakdownSpec, PropertyTimelineSpec, TimeRange,
        };
        use crate::services::traits::AnalyticsEvents;
        use crate::types::PropertyColumn;
        use sea_orm::ConnectionTrait;

        // Skip only when no container runtime is reachable; a database that
        // starts but fails to migrate must fail the test, not pass it unrun.
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                println!("SKIPPED: no container runtime, this test asserted NOTHING: {e}");
                return;
            }
            Err(e) => panic!("test database setup failed: {e:#}"),
        };
        let db = test_db.connection_arc();
        let (project, production, _, visitor) =
            super::super::tests::retention_project(db.as_ref(), "referrer-timeline-self-referrals")
                .await;
        let at = chrono::Utc::now() - chrono::Duration::minutes(10);
        for (n, referrer) in [
            "blog.example.test",
            "search.example.invalid",
            "",
            "app.example.test",
        ]
        .iter()
        .enumerate()
        {
            let session = format!("s-{n}");
            super::super::tests::retention_event(
                db.as_ref(),
                project,
                production,
                visitor,
                &session,
                "page_view",
                None,
                at,
            )
            .await;
            db.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE events SET hostname = 'app.example.test', referrer_hostname = NULLIF($2, '') \
                 WHERE project_id = $1 AND session_id = $3",
                [project.into(), (*referrer).into(), session.into()],
            ))
            .await
            .expect("set referrer");
        }
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO project_custom_domains \
             (project_id, environment_id, domain, status, created_at, updated_at) \
             VALUES ($1, $2, '*.example.test', 'active', now(), now())",
            [project.into(), production.into()],
        ))
        .await
        .expect("wildcard custom domain");

        let service = AnalyticsEventsService::new(db.clone());
        let range = TimeRange {
            start: chrono::Utc::now() - chrono::Duration::hours(2),
            end: chrono::Utc::now() + chrono::Duration::hours(1),
        };
        let scope = AnalyticsScope::project(project);
        let breakdown = service
            .query_property_breakdown(PropertyBreakdownSpec::new(
                range,
                scope,
                None,
                PropertyColumn::ReferrerHostname,
                "events",
                Some(20),
                None,
            ))
            .await
            .expect("breakdown");
        let timeline = service
            .query_property_timeline(PropertyTimelineSpec {
                range,
                scope,
                event_name: None,
                group_by_column: PropertyColumn::ReferrerHostname,
                aggregation_level: "events".to_string(),
                bucket_size: Some("1 day".to_string()),
                include_crawlers: false,
            })
            .await
            .expect("timeline");

        let totals = |items: Vec<(String, i64)>| {
            let mut by_value = std::collections::BTreeMap::new();
            for (value, count) in items {
                *by_value.entry(value).or_insert(0) += count;
            }
            by_value
        };
        let breakdown_totals = totals(
            breakdown
                .items
                .into_iter()
                .map(|i| (i.value, i.count))
                .collect(),
        );
        let timeline_totals = totals(
            timeline
                .items
                .into_iter()
                .map(|i| (i.value, i.count))
                .collect(),
        );
        let expected = std::collections::BTreeMap::from([
            ("Direct".to_string(), 1),
            ("search.example.invalid".to_string(), 1),
        ]);
        assert_eq!(breakdown_totals, expected);
        assert_eq!(timeline_totals, expected);
    }
}
