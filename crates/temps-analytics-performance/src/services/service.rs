// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::Result;
use sea_orm::{
    prelude::*, ActiveModelTrait, DatabaseBackend, FromQueryResult, QueryFilter, QueryOrder, Set,
    Statement,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_analytics_events::{VisitorBudget, VisitorCreationCap};
use temps_core::UtcDateTime;
use temps_entities::{performance_metrics, request_sessions, visitor};
use tracing::info;
use utoipa::ToSchema;
use woothee::parser::Parser;

#[derive(Debug)]
pub enum PerformanceError {
    DatabaseError(String),
    ProjectNotFound,
    /// A late CLS/INP update whose session and visitor match no sample of
    /// the project. Without one of them there is no way to tell which page's
    /// sample it belongs to, so nothing is updated.
    UnattributableUpdate {
        project_id: i32,
        session_id: Option<String>,
        visitor_id: Option<String>,
    },
    Other(String),
}

impl From<sea_orm::DbErr> for PerformanceError {
    fn from(err: sea_orm::DbErr) -> Self {
        PerformanceError::DatabaseError(err.to_string())
    }
}

/// Configuration for recording performance metrics
#[derive(Debug, Clone)]
pub struct RecordPerformanceMetricsConfig {
    pub project_id: i32,
    /// `None` when the host has no Temps environment (e.g. an app Temps does
    /// not deploy). The metric is still recorded — dropping it was the old
    /// behaviour and it lost web vitals silently.
    pub environment_id: Option<i32>,
    /// `None` when the environment has no live Temps deployment.
    pub deployment_id: Option<i32>,
    pub session_id: Option<String>,
    pub visitor_id: Option<String>,
    pub ip_address_id: Option<i32>,
    pub ttfb: Option<f32>,
    pub lcp: Option<f32>,
    pub fid: Option<f32>,
    pub fcp: Option<f32>,
    pub cls: Option<f32>,
    pub inp: Option<f32>,
    pub pathname: Option<String>,
    pub query: Option<String>,
    pub host: Option<String>,
    pub user_agent: Option<String>,
    pub screen_width: Option<i16>,
    pub screen_height: Option<i16>,
    pub viewport_width: Option<i16>,
    pub viewport_height: Option<i16>,
    pub language: Option<String>,
    /// The sample matched one of the project's traffic filters. Stored as
    /// `is_crawler`, which every Speed report already leaves out.
    pub excluded: bool,
    /// The sample carried its page's referrer, so `excluded` is its complete
    /// filter verdict. Only samples from older SDKs, which send no referrer,
    /// inherit an exclusion from their visitor: for everyone else the
    /// visitor's state describes an earlier visit, and may be cleared by an
    /// event that has not arrived yet.
    pub referrer_checked: bool,
    /// The request came from a hosting-provider network and the project
    /// excludes datacenter traffic. The sample is stored as usual (Speed
    /// applies that exclusion when read, so turning it off shows the sample
    /// again) but creates no visitor row, as no excluded sample does.
    pub datacenter_excluded: bool,
    /// The budget a visitor row this sample creates is charged to: shared
    /// with event ingest, and its own for a cookieless project's derived
    /// visitors on the project's host, which only ingest creates.
    pub visitor_budget: VisitorBudget,
}

/// Whether a traffic filter (not a bot user agent) hid this visitor, in a
/// way the Speed sample should inherit.
fn filter_hidden(visitor: &visitor::Model) -> bool {
    visitor.is_crawler && hidden_by_inherited_exclusion(visitor.crawler_name.as_deref())
}

/// Datacenter exclusion is the one exclusion a sample does not inherit:
/// Speed reports check hosting-provider IPs when read, honouring the
/// project's current choice, and a sample stored as excluded could never be
/// shown again if the project later turns datacenter exclusion off.
fn hidden_by_inherited_exclusion(crawler_name: Option<&str>) -> bool {
    crawler_name.is_some_and(|name| {
        name != temps_analytics_events::services::DATACENTER_CRAWLER_NAME
            && temps_analytics_events::traffic_settings::EXCLUSION_CRAWLER_NAMES.contains(&name)
    })
}

/// Configuration for updating performance metrics
#[derive(Debug, Clone)]
pub struct UpdatePerformanceMetricsConfig {
    pub project_id: i32,
    /// `None` when the host has no Temps environment; matched with `IS NULL`
    /// so it finds the row `record_performance_metrics` actually wrote.
    pub environment_id: Option<i32>,
    /// `None` when the environment has no live Temps deployment.
    pub deployment_id: Option<i32>,
    pub session_id: Option<String>,
    pub visitor_id: Option<String>,
    pub cls: Option<f32>,
    pub inp: Option<f32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PerformanceMetricsResponse {
    // Base metrics
    pub ttfb: Option<f32>,
    pub lcp: Option<f32>,
    pub fid: Option<f32>,
    pub fcp: Option<f32>,
    pub cls: Option<f32>,
    pub inp: Option<f32>,

    // P75 percentiles
    pub ttfb_p75: Option<f32>,
    pub lcp_p75: Option<f32>,
    pub fid_p75: Option<f32>,
    pub fcp_p75: Option<f32>,
    pub cls_p75: Option<f32>,
    pub inp_p75: Option<f32>,

    // P90 percentiles
    pub ttfb_p90: Option<f32>,
    pub lcp_p90: Option<f32>,
    pub fid_p90: Option<f32>,
    pub fcp_p90: Option<f32>,
    pub cls_p90: Option<f32>,
    pub inp_p90: Option<f32>,

    // P95 percentiles
    pub ttfb_p95: Option<f32>,
    pub lcp_p95: Option<f32>,
    pub fid_p95: Option<f32>,
    pub fcp_p95: Option<f32>,
    pub cls_p95: Option<f32>,
    pub inp_p95: Option<f32>,

    // P99 percentiles
    pub ttfb_p99: Option<f32>,
    pub lcp_p99: Option<f32>,
    pub fid_p99: Option<f32>,
    pub fcp_p99: Option<f32>,
    pub cls_p99: Option<f32>,
    pub inp_p99: Option<f32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MetricsOverTimeResponse {
    pub timestamps: Vec<String>,
    // Time series data
    pub ttfb: Vec<Option<f32>>,
    pub lcp: Vec<Option<f32>>,
    pub fid: Vec<Option<f32>>,
    pub fcp: Vec<Option<f32>>,
    pub cls: Vec<Option<f32>>,
    pub inp: Vec<Option<f32>>,

    // Single values for percentiles
    pub ttfb_p75: Option<f32>,
    pub lcp_p75: Option<f32>,
    pub fid_p75: Option<f32>,
    pub fcp_p75: Option<f32>,
    pub cls_p75: Option<f32>,
    pub inp_p75: Option<f32>,

    pub ttfb_p90: Option<f32>,
    pub lcp_p90: Option<f32>,
    pub fid_p90: Option<f32>,
    pub fcp_p90: Option<f32>,
    pub cls_p90: Option<f32>,
    pub inp_p90: Option<f32>,

    pub ttfb_p95: Option<f32>,
    pub lcp_p95: Option<f32>,
    pub fid_p95: Option<f32>,
    pub fcp_p95: Option<f32>,
    pub cls_p95: Option<f32>,
    pub inp_p95: Option<f32>,

    pub ttfb_p99: Option<f32>,
    pub lcp_p99: Option<f32>,
    pub fid_p99: Option<f32>,
    pub fcp_p99: Option<f32>,
    pub cls_p99: Option<f32>,
    pub inp_p99: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Path,
    Country,
    Region,
    City,
    DeviceType,
    Browser,
    OperatingSystem,
}

impl GroupBy {
    /// SQL grouping expression, response `grouped_by` name, and whether the
    /// dimension needs the `ip_geolocations ig` join.
    fn sql_parts(self) -> (&'static str, &'static str, bool) {
        match self {
            GroupBy::Path => ("COALESCE(pm.pathname, 'Unknown')", "path", false),
            GroupBy::Country => ("COALESCE(ig.country, 'Unknown')", "country", true),
            GroupBy::Region => ("COALESCE(ig.region, 'Unknown')", "region", true),
            GroupBy::City => ("COALESCE(ig.city, 'Unknown')", "city", true),
            GroupBy::DeviceType => (
                // device_type stores woothee categories ("pc", "smartphone", ...)
                "CASE WHEN pm.device_type IN ('smartphone', 'mobilephone') THEN 'Mobile' WHEN pm.device_type = 'pc' THEN 'Desktop' ELSE 'Unknown' END",
                "device_type",
                false,
            ),
            GroupBy::Browser => ("COALESCE(pm.browser, 'Unknown')", "browser", false),
            GroupBy::OperatingSystem => (
                "COALESCE(pm.operating_system, 'Unknown')",
                "operating_system",
                false,
            ),
        }
    }
}

/// Optional segment filters for the performance read endpoints, mirroring
/// analytics' `VisitorSegmentFilters`. Each filter narrows results to samples
/// matching the dimension value, so metrics can be scoped to e.g. one page,
/// one browser, or one country. Geographic filters resolve via
/// `ip_geolocations`; the rest live directly on `performance_metrics`.
#[derive(Debug, Deserialize, Clone, Default, ToSchema)]
pub struct SpeedSegmentFilters {
    /// Page pathname (matches `performance_metrics.pathname` exactly).
    /// `path` is accepted as an alias: callers that guessed the obvious name
    /// were otherwise silently served unfiltered results, since unknown
    /// query parameters are ignored.
    #[serde(alias = "path")]
    pub filter_path: Option<String>,
    /// Geolocation country (matches `ip_geolocations.country`)
    pub filter_country: Option<String>,
    /// Geolocation region (matches `ip_geolocations.region`)
    pub filter_region: Option<String>,
    /// Geolocation city (matches `ip_geolocations.city`)
    pub filter_city: Option<String>,
    /// Browser name (matches `performance_metrics.browser`)
    pub filter_browser: Option<String>,
    /// Operating system (matches `performance_metrics.operating_system`)
    pub filter_operating_system: Option<String>,
}

impl SpeedSegmentFilters {
    fn needs_geo_join(&self) -> bool {
        self.filter_country.is_some() || self.filter_region.is_some() || self.filter_city.is_some()
    }
}

/// Metrics the grouped breakdown reports p50/p75/p90 for. Column names on
/// `performance_metrics`; never user input.
const GROUPED_PERCENTILE_METRICS: [&str; 5] = ["lcp", "cls", "inp", "fcp", "ttfb"];

#[derive(Debug, Serialize, ToSchema)]
pub struct GroupedPageMetric {
    pub group_key: String,
    /// ISO 3166-1 alpha-2 code of the group's country. Populated for the
    /// geographic dimensions (country/region/city) so clients can match map
    /// geometries without name-based lookups; null otherwise.
    pub country_code: Option<String>,
    /// Mean Largest Contentful Paint (ms). A mean is pulled far off by a
    /// handful of extreme beacons; prefer `lcp_p75` for ranking groups.
    pub lcp: Option<f32>,
    /// Mean Cumulative Layout Shift (score).
    pub cls: Option<f32>,
    /// Mean Interaction to Next Paint (ms).
    pub inp: Option<f32>,
    /// Mean First Contentful Paint (ms).
    pub fcp: Option<f32>,
    /// Mean Time to First Byte (ms).
    pub ttfb: Option<f32>,
    /// 50th percentile Largest Contentful Paint (ms). Null when no sample in
    /// the group reported it.
    pub lcp_p50: Option<f32>,
    /// 75th percentile Largest Contentful Paint (ms) — the Core Web Vitals assessment percentile. Null when no sample in
    /// the group reported it.
    pub lcp_p75: Option<f32>,
    /// 90th percentile Largest Contentful Paint (ms). Null when no sample in
    /// the group reported it.
    pub lcp_p90: Option<f32>,
    /// 50th percentile Cumulative Layout Shift (score). Null when no sample in
    /// the group reported it.
    pub cls_p50: Option<f32>,
    /// 75th percentile Cumulative Layout Shift (score) — the Core Web Vitals assessment percentile. Null when no sample in
    /// the group reported it.
    pub cls_p75: Option<f32>,
    /// 90th percentile Cumulative Layout Shift (score). Null when no sample in
    /// the group reported it.
    pub cls_p90: Option<f32>,
    /// 50th percentile Interaction to Next Paint (ms). Null when no sample in
    /// the group reported it.
    pub inp_p50: Option<f32>,
    /// 75th percentile Interaction to Next Paint (ms) — the Core Web Vitals assessment percentile. Null when no sample in
    /// the group reported it.
    pub inp_p75: Option<f32>,
    /// 90th percentile Interaction to Next Paint (ms). Null when no sample in
    /// the group reported it.
    pub inp_p90: Option<f32>,
    /// 50th percentile First Contentful Paint (ms). Null when no sample in
    /// the group reported it.
    pub fcp_p50: Option<f32>,
    /// 75th percentile First Contentful Paint (ms) — the Core Web Vitals assessment percentile. Null when no sample in
    /// the group reported it.
    pub fcp_p75: Option<f32>,
    /// 90th percentile First Contentful Paint (ms). Null when no sample in
    /// the group reported it.
    pub fcp_p90: Option<f32>,
    /// 50th percentile Time to First Byte (ms). Null when no sample in
    /// the group reported it.
    pub ttfb_p50: Option<f32>,
    /// 75th percentile Time to First Byte (ms) — the Core Web Vitals assessment percentile. Null when no sample in
    /// the group reported it.
    pub ttfb_p75: Option<f32>,
    /// 90th percentile Time to First Byte (ms). Null when no sample in
    /// the group reported it.
    pub ttfb_p90: Option<f32>,
    /// Beacons in the group. Each beacon may carry only some metrics, so a
    /// metric's own sample count can be lower.
    pub events: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GroupedPageMetricsResponse {
    pub groups: Vec<GroupedPageMetric>,
    pub total_events: i64,
    pub grouped_by: String,
}

pub struct PerformanceService {
    db: Arc<DatabaseConnection>,
    /// The per-project budget for new visitor rows, shared with event
    /// ingest, so a Speed sample is no way around it.
    visitor_creation_cap: Arc<VisitorCreationCap>,
}

impl PerformanceService {
    pub fn new(db: Arc<DatabaseConnection>, visitor_creation_cap: Arc<VisitorCreationCap>) -> Self {
        Self {
            db,
            visitor_creation_cap,
        }
    }

    /// The row id of session `session_id` if it belongs to `project_id`.
    /// `request_sessions` carries no project, so it is proven through the
    /// session's visitor row: a session of another project, or one not yet
    /// linked to a visitor, is not this project's and links nothing.
    async fn session_row_in_project(
        &self,
        project_id: i32,
        session_id: &str,
    ) -> Result<Option<i32>, PerformanceError> {
        Ok(request_sessions::Entity::find()
            .inner_join(visitor::Entity)
            .filter(request_sessions::Column::SessionId.eq(session_id))
            .filter(visitor::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .map(|s| s.id))
    }

    /// The id of the visitor row of `visitor_id` in `project_id`, creating it
    /// when the sample arrived before the page view did. Mirrors the
    /// placeholder session-replay init writes (same columns, same
    /// `ON CONFLICT (visitor_id, project_id)` key) plus the request's
    /// location, as event ingest records it (`None` without GeoIP): no
    /// attribution, `has_activity` left `false`, which the page view's ingest
    /// fills in and flips when it touches the row. The sample is then linked
    /// to its visitor, so a late update finds it on any server and after a
    /// restart, and deleting the person deletes it.
    async fn ensure_visitor_row(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        visitor_id: &str,
        user_agent: Option<&str>,
        ip_address_id: Option<i32>,
    ) -> Result<i32, PerformanceError> {
        let now = chrono::Utc::now();
        let stmt = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"INSERT INTO visitor (
                visitor_id, project_id, environment_id,
                first_seen, last_seen,
                user_agent, ip_address_id, is_crawler, crawler_name, has_activity,
                first_referrer, first_referrer_hostname, first_channel,
                first_utm_source, first_utm_medium, first_utm_campaign
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, false, NULL, false,
                NULL, NULL, NULL, NULL, NULL, NULL
            )
            ON CONFLICT (visitor_id, project_id) DO UPDATE SET
                first_seen = LEAST(visitor.first_seen, EXCLUDED.first_seen),
                last_seen = GREATEST(visitor.last_seen, EXCLUDED.last_seen),
                ip_address_id = COALESCE(visitor.ip_address_id, EXCLUDED.ip_address_id)
            RETURNING id"#,
            [
                visitor_id.to_string().into(),
                project_id.into(),
                environment_id.into(),
                now.into(),
                now.into(),
                user_agent.map(str::to_string).into(),
                ip_address_id.into(),
            ],
        );
        let row = self.db.query_one(stmt).await?.ok_or_else(|| {
            PerformanceError::DatabaseError(format!(
                "visitor upsert for a Speed sample of project {project_id} returned no row"
            ))
        })?;
        row.try_get::<i32>("", "id")
            .map_err(|e| PerformanceError::DatabaseError(e.to_string()))
    }

    /// The metrics of the project, environment and deployment an update is
    /// scoped to, newest first.
    fn metrics_in_scope(
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> sea_orm::Select<performance_metrics::Entity> {
        performance_metrics::Entity::find()
            .filter(performance_metrics::Column::ProjectId.eq(project_id))
            // `= NULL` matches nothing in SQL, so an unscoped metric has to be
            // located with `IS NULL` or the late CLS/INP update silently finds
            // no row and errors out.
            .filter(match environment_id {
                Some(env_id) => performance_metrics::Column::EnvironmentId.eq(env_id),
                None => performance_metrics::Column::EnvironmentId.is_null(),
            })
            .filter(match deployment_id {
                Some(dep_id) => performance_metrics::Column::DeploymentId.eq(dep_id),
                None => performance_metrics::Column::DeploymentId.is_null(),
            })
            .order_by_desc(performance_metrics::Column::RecordedAt)
    }

    /// Translate frontend device type filter values ("desktop", "mobile") to the
    /// woothee category values stored in the database ("pc", "smartphone", "mobilephone").
    fn woothee_device_types(device_type: &str) -> Vec<String> {
        match device_type.to_lowercase().as_str() {
            "desktop" => vec!["pc".to_string()],
            "mobile" => vec!["smartphone".to_string(), "mobilephone".to_string()],
            // Pass through as-is for any other value (e.g. direct woothee categories)
            other => vec![other.to_string()],
        }
    }

    /// Build the WHERE clause and params shared by the performance read
    /// queries. All columns are qualified with the `pm.` alias so the clause
    /// works with or without the `ip_geolocations ig` join; the returned bool
    /// says whether that join is required (any geographic filter present, or
    /// bot exclusion — which checks `ig.is_hosting_provider`).
    ///
    /// Unless `include_bots` is set, samples are excluded when the UA parsed
    /// as a crawler (`pm.is_crawler`) or the IP belongs to a hosting provider
    /// (`ig.is_hosting_provider`) — headless browsers in datacenters report
    /// wildly unrepresentative timings but carry normal Chrome user agents,
    /// so the ASN signal is the one that actually catches them. The hosting
    /// check is skipped for projects that turned off datacenter exclusion in
    /// their analytics settings. Nothing is dropped at ingest; this is purely
    /// a read-time view.
    #[allow(clippy::too_many_arguments)]
    fn build_where(
        project_id: i32,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        device_type: Option<String>,
        filters: &SpeedSegmentFilters,
        include_bots: bool,
    ) -> (String, Vec<sea_orm::Value>, bool) {
        let mut conditions = vec![
            "pm.project_id = $1".to_string(),
            "pm.recorded_at >= $2".to_string(),
            "pm.recorded_at <= $3".to_string(),
        ];
        if !include_bots {
            conditions.push("pm.is_crawler = false".to_string());
            conditions.push(temps_analytics::datacenter::hosting_traffic_counted(
                "ig", "$1",
            ));
        }
        let mut params: Vec<sea_orm::Value> =
            vec![project_id.into(), start_date.into(), end_date.into()];
        let mut idx = 3;

        if let Some(env_id) = environment_id {
            idx += 1;
            conditions.push(format!("pm.environment_id = ${}", idx));
            params.push(env_id.into());
        }

        if let Some(dep_id) = deployment_id {
            idx += 1;
            conditions.push(format!("pm.deployment_id = ${}", idx));
            params.push(dep_id.into());
        }

        if let Some(ref device) = device_type {
            let categories = Self::woothee_device_types(device);
            let placeholders: Vec<String> = categories
                .iter()
                .map(|c| {
                    idx += 1;
                    params.push(c.clone().into());
                    format!("${}", idx)
                })
                .collect();
            conditions.push(format!("pm.device_type IN ({})", placeholders.join(", ")));
        }

        let mut push_eq = |column: &str, value: &Option<String>| {
            if let Some(v) = value {
                idx += 1;
                conditions.push(format!("{} = ${}", column, idx));
                params.push(v.clone().into());
            }
        };
        push_eq("pm.pathname", &filters.filter_path);
        push_eq("pm.browser", &filters.filter_browser);
        push_eq("pm.operating_system", &filters.filter_operating_system);
        push_eq("ig.country", &filters.filter_country);
        push_eq("ig.region", &filters.filter_region);
        push_eq("ig.city", &filters.filter_city);

        let needs_geo_join = filters.needs_geo_join() || !include_bots;
        (conditions.join(" AND "), params, needs_geo_join)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_metrics(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        device_type: Option<String>,
        filters: &SpeedSegmentFilters,
        include_bots: bool,
    ) -> Result<PerformanceMetricsResponse, PerformanceError> {
        let (where_clause, params, needs_geo_join) = Self::build_where(
            project_id,
            start_date,
            end_date,
            environment_id,
            deployment_id,
            device_type,
            filters,
            include_bots,
        );
        let geo_join = if needs_geo_join {
            "LEFT JOIN ip_geolocations ig ON pm.ip_address_id = ig.id"
        } else {
            ""
        };

        // Use SQL percentile_cont to compute all stats in a single query — no data loaded into Rust
        let sql = format!(
            r#"
            SELECT
                AVG(ttfb)::float4 as ttfb_avg,
                AVG(lcp)::float4 as lcp_avg,
                AVG(fid)::float4 as fid_avg,
                AVG(fcp)::float4 as fcp_avg,
                AVG(cls)::float4 as cls_avg,
                AVG(inp)::float4 as inp_avg,
                (percentile_cont(0.75) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p75,
                (percentile_cont(0.75) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p75,
                (percentile_cont(0.75) WITHIN GROUP (ORDER BY fid))::float4 as fid_p75,
                (percentile_cont(0.75) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p75,
                (percentile_cont(0.75) WITHIN GROUP (ORDER BY cls))::float4 as cls_p75,
                (percentile_cont(0.75) WITHIN GROUP (ORDER BY inp))::float4 as inp_p75,
                (percentile_cont(0.90) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p90,
                (percentile_cont(0.90) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p90,
                (percentile_cont(0.90) WITHIN GROUP (ORDER BY fid))::float4 as fid_p90,
                (percentile_cont(0.90) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p90,
                (percentile_cont(0.90) WITHIN GROUP (ORDER BY cls))::float4 as cls_p90,
                (percentile_cont(0.90) WITHIN GROUP (ORDER BY inp))::float4 as inp_p90,
                (percentile_cont(0.95) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p95,
                (percentile_cont(0.95) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p95,
                (percentile_cont(0.95) WITHIN GROUP (ORDER BY fid))::float4 as fid_p95,
                (percentile_cont(0.95) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p95,
                (percentile_cont(0.95) WITHIN GROUP (ORDER BY cls))::float4 as cls_p95,
                (percentile_cont(0.95) WITHIN GROUP (ORDER BY inp))::float4 as inp_p95,
                (percentile_cont(0.99) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p99,
                (percentile_cont(0.99) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p99,
                (percentile_cont(0.99) WITHIN GROUP (ORDER BY fid))::float4 as fid_p99,
                (percentile_cont(0.99) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p99,
                (percentile_cont(0.99) WITHIN GROUP (ORDER BY cls))::float4 as cls_p99,
                (percentile_cont(0.99) WITHIN GROUP (ORDER BY inp))::float4 as inp_p99
            FROM performance_metrics pm
            {}
            WHERE {}
            "#,
            geo_join, where_clause
        );

        #[derive(FromQueryResult)]
        struct PercentileRow {
            ttfb_avg: Option<f32>,
            lcp_avg: Option<f32>,
            fid_avg: Option<f32>,
            fcp_avg: Option<f32>,
            cls_avg: Option<f32>,
            inp_avg: Option<f32>,
            ttfb_p75: Option<f32>,
            lcp_p75: Option<f32>,
            fid_p75: Option<f32>,
            fcp_p75: Option<f32>,
            cls_p75: Option<f32>,
            inp_p75: Option<f32>,
            ttfb_p90: Option<f32>,
            lcp_p90: Option<f32>,
            fid_p90: Option<f32>,
            fcp_p90: Option<f32>,
            cls_p90: Option<f32>,
            inp_p90: Option<f32>,
            ttfb_p95: Option<f32>,
            lcp_p95: Option<f32>,
            fid_p95: Option<f32>,
            fcp_p95: Option<f32>,
            cls_p95: Option<f32>,
            inp_p95: Option<f32>,
            ttfb_p99: Option<f32>,
            lcp_p99: Option<f32>,
            fid_p99: Option<f32>,
            fcp_p99: Option<f32>,
            cls_p99: Option<f32>,
            inp_p99: Option<f32>,
        }

        let row = PercentileRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            params,
        ))
        .one(self.db.as_ref())
        .await?;

        let row = row.unwrap_or(PercentileRow {
            ttfb_avg: None,
            lcp_avg: None,
            fid_avg: None,
            fcp_avg: None,
            cls_avg: None,
            inp_avg: None,
            ttfb_p75: None,
            lcp_p75: None,
            fid_p75: None,
            fcp_p75: None,
            cls_p75: None,
            inp_p75: None,
            ttfb_p90: None,
            lcp_p90: None,
            fid_p90: None,
            fcp_p90: None,
            cls_p90: None,
            inp_p90: None,
            ttfb_p95: None,
            lcp_p95: None,
            fid_p95: None,
            fcp_p95: None,
            cls_p95: None,
            inp_p95: None,
            ttfb_p99: None,
            lcp_p99: None,
            fid_p99: None,
            fcp_p99: None,
            cls_p99: None,
            inp_p99: None,
        });

        Ok(PerformanceMetricsResponse {
            ttfb: row.ttfb_avg,
            lcp: row.lcp_avg,
            fid: row.fid_avg,
            fcp: row.fcp_avg,
            cls: row.cls_avg,
            inp: row.inp_avg,
            ttfb_p75: row.ttfb_p75,
            lcp_p75: row.lcp_p75,
            fid_p75: row.fid_p75,
            fcp_p75: row.fcp_p75,
            cls_p75: row.cls_p75,
            inp_p75: row.inp_p75,
            ttfb_p90: row.ttfb_p90,
            lcp_p90: row.lcp_p90,
            fid_p90: row.fid_p90,
            fcp_p90: row.fcp_p90,
            cls_p90: row.cls_p90,
            inp_p90: row.inp_p90,
            ttfb_p95: row.ttfb_p95,
            lcp_p95: row.lcp_p95,
            fid_p95: row.fid_p95,
            fcp_p95: row.fcp_p95,
            cls_p95: row.cls_p95,
            inp_p95: row.inp_p95,
            ttfb_p99: row.ttfb_p99,
            lcp_p99: row.lcp_p99,
            fid_p99: row.fid_p99,
            fcp_p99: row.fcp_p99,
            cls_p99: row.cls_p99,
            inp_p99: row.inp_p99,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_metrics_over_time(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        device_type: Option<String>,
        filters: &SpeedSegmentFilters,
        include_bots: bool,
    ) -> Result<MetricsOverTimeResponse, PerformanceError> {
        let (where_clause, params, needs_geo_join) = Self::build_where(
            project_id,
            start_date,
            end_date,
            environment_id,
            deployment_id,
            device_type,
            filters,
            include_bots,
        );
        let geo_join = if needs_geo_join {
            "LEFT JOIN ip_geolocations ig ON pm.ip_address_id = ig.id"
        } else {
            ""
        };

        // Single SQL query: percentiles + time-bucketed averages in one round-trip.
        // The percentiles CTE computes aggregates without loading rows into Rust.
        // The time_series CTE uses time_bucket (TimescaleDB) for hourly averages.
        let sql = format!(
            r#"
            WITH percentiles AS (
                SELECT
                    AVG(ttfb)::float4 as ttfb_avg,
                    AVG(lcp)::float4 as lcp_avg,
                    AVG(fid)::float4 as fid_avg,
                    AVG(fcp)::float4 as fcp_avg,
                    AVG(cls)::float4 as cls_avg,
                    AVG(inp)::float4 as inp_avg,
                    (percentile_cont(0.75) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p75,
                    (percentile_cont(0.75) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p75,
                    (percentile_cont(0.75) WITHIN GROUP (ORDER BY fid))::float4 as fid_p75,
                    (percentile_cont(0.75) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p75,
                    (percentile_cont(0.75) WITHIN GROUP (ORDER BY cls))::float4 as cls_p75,
                    (percentile_cont(0.75) WITHIN GROUP (ORDER BY inp))::float4 as inp_p75,
                    (percentile_cont(0.90) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p90,
                    (percentile_cont(0.90) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p90,
                    (percentile_cont(0.90) WITHIN GROUP (ORDER BY fid))::float4 as fid_p90,
                    (percentile_cont(0.90) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p90,
                    (percentile_cont(0.90) WITHIN GROUP (ORDER BY cls))::float4 as cls_p90,
                    (percentile_cont(0.90) WITHIN GROUP (ORDER BY inp))::float4 as inp_p90,
                    (percentile_cont(0.95) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p95,
                    (percentile_cont(0.95) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p95,
                    (percentile_cont(0.95) WITHIN GROUP (ORDER BY fid))::float4 as fid_p95,
                    (percentile_cont(0.95) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p95,
                    (percentile_cont(0.95) WITHIN GROUP (ORDER BY cls))::float4 as cls_p95,
                    (percentile_cont(0.95) WITHIN GROUP (ORDER BY inp))::float4 as inp_p95,
                    (percentile_cont(0.99) WITHIN GROUP (ORDER BY ttfb))::float4 as ttfb_p99,
                    (percentile_cont(0.99) WITHIN GROUP (ORDER BY lcp))::float4 as lcp_p99,
                    (percentile_cont(0.99) WITHIN GROUP (ORDER BY fid))::float4 as fid_p99,
                    (percentile_cont(0.99) WITHIN GROUP (ORDER BY fcp))::float4 as fcp_p99,
                    (percentile_cont(0.99) WITHIN GROUP (ORDER BY cls))::float4 as cls_p99,
                    (percentile_cont(0.99) WITHIN GROUP (ORDER BY inp))::float4 as inp_p99
                FROM performance_metrics pm
                {geo_join}
                WHERE {where_clause}
            ),
            time_series AS (
                SELECT
                    time_bucket('1 hour', pm.recorded_at) as bucket,
                    AVG(ttfb)::float4 as ttfb,
                    AVG(lcp)::float4 as lcp,
                    AVG(fid)::float4 as fid,
                    AVG(fcp)::float4 as fcp,
                    AVG(cls)::float4 as cls,
                    AVG(inp)::float4 as inp
                FROM performance_metrics pm
                {geo_join}
                WHERE {where_clause}
                GROUP BY bucket
                ORDER BY bucket ASC
            )
            SELECT
                ts.bucket as "timestamp",
                ts.ttfb, ts.lcp, ts.fid, ts.fcp, ts.cls, ts.inp,
                p.ttfb_p75, p.lcp_p75, p.fid_p75, p.fcp_p75, p.cls_p75, p.inp_p75,
                p.ttfb_p90, p.lcp_p90, p.fid_p90, p.fcp_p90, p.cls_p90, p.inp_p90,
                p.ttfb_p95, p.lcp_p95, p.fid_p95, p.fcp_p95, p.cls_p95, p.inp_p95,
                p.ttfb_p99, p.lcp_p99, p.fid_p99, p.fcp_p99, p.cls_p99, p.inp_p99
            FROM time_series ts
            CROSS JOIN percentiles p
            "#,
            geo_join = geo_join,
            where_clause = where_clause
        );

        // The CTE references the same WHERE twice, but with the same param positions.
        // PostgreSQL allows re-use of $N placeholders, so we pass params once.

        #[derive(FromQueryResult)]
        struct OverTimeRow {
            timestamp: UtcDateTime,
            ttfb: Option<f32>,
            lcp: Option<f32>,
            fid: Option<f32>,
            fcp: Option<f32>,
            cls: Option<f32>,
            inp: Option<f32>,
            ttfb_p75: Option<f32>,
            lcp_p75: Option<f32>,
            fid_p75: Option<f32>,
            fcp_p75: Option<f32>,
            cls_p75: Option<f32>,
            inp_p75: Option<f32>,
            ttfb_p90: Option<f32>,
            lcp_p90: Option<f32>,
            fid_p90: Option<f32>,
            fcp_p90: Option<f32>,
            cls_p90: Option<f32>,
            inp_p90: Option<f32>,
            ttfb_p95: Option<f32>,
            lcp_p95: Option<f32>,
            fid_p95: Option<f32>,
            fcp_p95: Option<f32>,
            cls_p95: Option<f32>,
            inp_p95: Option<f32>,
            ttfb_p99: Option<f32>,
            lcp_p99: Option<f32>,
            fid_p99: Option<f32>,
            fcp_p99: Option<f32>,
            cls_p99: Option<f32>,
            inp_p99: Option<f32>,
        }

        let rows = OverTimeRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            params,
        ))
        .all(self.db.as_ref())
        .await?;

        let mut result = MetricsOverTimeResponse {
            timestamps: Vec::with_capacity(rows.len()),
            ttfb: Vec::with_capacity(rows.len()),
            lcp: Vec::with_capacity(rows.len()),
            fid: Vec::with_capacity(rows.len()),
            fcp: Vec::with_capacity(rows.len()),
            cls: Vec::with_capacity(rows.len()),
            inp: Vec::with_capacity(rows.len()),
            // Percentiles are the same for every row; take from first (or None if empty)
            ttfb_p75: None,
            lcp_p75: None,
            fid_p75: None,
            fcp_p75: None,
            cls_p75: None,
            inp_p75: None,
            ttfb_p90: None,
            lcp_p90: None,
            fid_p90: None,
            fcp_p90: None,
            cls_p90: None,
            inp_p90: None,
            ttfb_p95: None,
            lcp_p95: None,
            fid_p95: None,
            fcp_p95: None,
            cls_p95: None,
            inp_p95: None,
            ttfb_p99: None,
            lcp_p99: None,
            fid_p99: None,
            fcp_p99: None,
            cls_p99: None,
            inp_p99: None,
        };

        if let Some(first) = rows.first() {
            result.ttfb_p75 = first.ttfb_p75;
            result.lcp_p75 = first.lcp_p75;
            result.fid_p75 = first.fid_p75;
            result.fcp_p75 = first.fcp_p75;
            result.cls_p75 = first.cls_p75;
            result.inp_p75 = first.inp_p75;
            result.ttfb_p90 = first.ttfb_p90;
            result.lcp_p90 = first.lcp_p90;
            result.fid_p90 = first.fid_p90;
            result.fcp_p90 = first.fcp_p90;
            result.cls_p90 = first.cls_p90;
            result.inp_p90 = first.inp_p90;
            result.ttfb_p95 = first.ttfb_p95;
            result.lcp_p95 = first.lcp_p95;
            result.fid_p95 = first.fid_p95;
            result.fcp_p95 = first.fcp_p95;
            result.cls_p95 = first.cls_p95;
            result.inp_p95 = first.inp_p95;
            result.ttfb_p99 = first.ttfb_p99;
            result.lcp_p99 = first.lcp_p99;
            result.fid_p99 = first.fid_p99;
            result.fcp_p99 = first.fcp_p99;
            result.cls_p99 = first.cls_p99;
            result.inp_p99 = first.inp_p99;
        }

        for row in &rows {
            result.timestamps.push(row.timestamp.to_rfc3339());
            result.ttfb.push(row.ttfb);
            result.lcp.push(row.lcp);
            result.fid.push(row.fid);
            result.fcp.push(row.fcp);
            result.cls.push(row.cls);
            result.inp.push(row.inp);
        }

        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_grouped_page_metrics(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        device_type: Option<String>,
        filters: &SpeedSegmentFilters,
        include_bots: bool,
        group_by: GroupBy,
    ) -> Result<GroupedPageMetricsResponse, PerformanceError> {
        // Determine the grouping field and column. Non-geographic dimensions
        // live directly on performance_metrics; country/region/city need the
        // ip_geolocations join via pm.ip_address_id — as do any geographic
        // segment filters, regardless of the grouping dimension.
        let (group_field, group_by_name, group_needs_geo) = group_by.sql_parts();
        let (where_clause, params, filters_need_geo) = Self::build_where(
            project_id,
            start_date,
            end_date,
            environment_id,
            deployment_id,
            device_type,
            filters,
            include_bots,
        );
        let needs_geo_join = group_needs_geo || filters_need_geo;
        let geo_join = if needs_geo_join {
            "LEFT JOIN ip_geolocations ig ON pm.ip_address_id = ig.id"
        } else {
            ""
        };
        // For geographic groupings, surface the ISO country code so clients
        // (e.g. a world-map view) can match geometries by code, not by name.
        let country_code_expr = if group_needs_geo {
            "MIN(ig.country_code)"
        } else {
            "NULL"
        };

        // AVG() over real columns returns double precision in Postgres, so
        // every aggregate is cast to ::float8 and decoded as f64. Percentiles
        // use the array form of percentile_cont so each metric is sorted once
        // for all three, and are unpacked in the outer query.
        let percentile_columns: String = GROUPED_PERCENTILE_METRICS
            .iter()
            .map(|metric| {
                format!(
                    ", percentile_cont(ARRAY[0.5, 0.75, 0.9]::float8[]) \
                     WITHIN GROUP (ORDER BY pm.{metric}) as {metric}_pct"
                )
            })
            .collect();
        let percentile_outputs: String = GROUPED_PERCENTILE_METRICS
            .iter()
            .map(|metric| {
                format!(
                    ", g.{metric}_pct[1] as {metric}_p50, \
                     g.{metric}_pct[2] as {metric}_p75, \
                     g.{metric}_pct[3] as {metric}_p90"
                )
            })
            .collect();
        let query = format!(
            r#"
            SELECT
                g.group_key,
                g.country_code,
                g.lcp,
                g.cls,
                g.inp,
                g.fcp,
                g.ttfb,
                g.events{percentile_outputs}
            FROM (
                SELECT
                    {group_field} as group_key,
                    {country_code_expr} as country_code,
                    AVG(pm.lcp)::float8 as lcp,
                    AVG(pm.cls)::float8 as cls,
                    AVG(pm.inp)::float8 as inp,
                    AVG(pm.fcp)::float8 as fcp,
                    AVG(pm.ttfb)::float8 as ttfb,
                    COUNT(*) as events{percentile_columns}
                FROM performance_metrics pm
                {geo_join}
                WHERE {where_clause}
                GROUP BY {group_field}
                HAVING COUNT(*) >= 1
                ORDER BY events DESC, group_key
                LIMIT 100
            ) g
            ORDER BY g.events DESC, g.group_key
            "#
        );

        info!("Executing grouped page metrics query: {}", query);

        // Execute query using TimescaleDB-optimized aggregation
        #[derive(FromQueryResult)]
        struct GroupedMetricResult {
            group_key: Option<String>,
            country_code: Option<String>,
            lcp: Option<f64>,
            cls: Option<f64>,
            inp: Option<f64>,
            fcp: Option<f64>,
            ttfb: Option<f64>,
            events: i64,
            lcp_p50: Option<f64>,
            lcp_p75: Option<f64>,
            lcp_p90: Option<f64>,
            cls_p50: Option<f64>,
            cls_p75: Option<f64>,
            cls_p90: Option<f64>,
            inp_p50: Option<f64>,
            inp_p75: Option<f64>,
            inp_p90: Option<f64>,
            fcp_p50: Option<f64>,
            fcp_p75: Option<f64>,
            fcp_p90: Option<f64>,
            ttfb_p50: Option<f64>,
            ttfb_p75: Option<f64>,
            ttfb_p90: Option<f64>,
        }

        let results = GroupedMetricResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &query,
            params,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|e| {
            PerformanceError::DatabaseError(format!(
                "Failed to execute grouped page metrics query: {}",
                e
            ))
        })?;

        let groups: Vec<GroupedPageMetric> = results
            .into_iter()
            .filter_map(|r| {
                r.group_key.map(|key| GroupedPageMetric {
                    group_key: key,
                    country_code: r.country_code,
                    lcp: r.lcp.map(|v| v as f32),
                    cls: r.cls.map(|v| v as f32),
                    inp: r.inp.map(|v| v as f32),
                    fcp: r.fcp.map(|v| v as f32),
                    ttfb: r.ttfb.map(|v| v as f32),
                    lcp_p50: r.lcp_p50.map(|v| v as f32),
                    lcp_p75: r.lcp_p75.map(|v| v as f32),
                    lcp_p90: r.lcp_p90.map(|v| v as f32),
                    cls_p50: r.cls_p50.map(|v| v as f32),
                    cls_p75: r.cls_p75.map(|v| v as f32),
                    cls_p90: r.cls_p90.map(|v| v as f32),
                    inp_p50: r.inp_p50.map(|v| v as f32),
                    inp_p75: r.inp_p75.map(|v| v as f32),
                    inp_p90: r.inp_p90.map(|v| v as f32),
                    fcp_p50: r.fcp_p50.map(|v| v as f32),
                    fcp_p75: r.fcp_p75.map(|v| v as f32),
                    fcp_p90: r.fcp_p90.map(|v| v as f32),
                    ttfb_p50: r.ttfb_p50.map(|v| v as f32),
                    ttfb_p75: r.ttfb_p75.map(|v| v as f32),
                    ttfb_p90: r.ttfb_p90.map(|v| v as f32),
                    events: r.events,
                })
            })
            .collect();

        let total_events = groups.iter().map(|g| g.events).sum();

        Ok(GroupedPageMetricsResponse {
            groups,
            total_events,
            grouped_by: group_by_name.to_string(),
        })
    }

    /// Record performance metrics from client
    pub async fn record_performance_metrics(
        &self,
        config: RecordPerformanceMetricsConfig,
    ) -> Result<(), PerformanceError> {
        info!(
            "Recording performance metrics for project: {}, session: {:?}, visitor: {:?}",
            config.project_id, config.session_id, config.visitor_id
        );

        // Parse User-Agent header using woothee
        let parser = Parser::new();
        let (browser, browser_version, operating_system, operating_system_version, device_type) =
            if let Some(ua_str) = config.user_agent.as_deref() {
                if let Some(result) = parser.parse(ua_str) {
                    let browser = if result.name != "UNKNOWN" {
                        Some(result.name.to_string())
                    } else {
                        None
                    };
                    let browser_version = if !result.version.is_empty() {
                        Some(result.version.to_string())
                    } else {
                        None
                    };
                    let operating_system = if result.os != "UNKNOWN" {
                        Some(result.os.to_string())
                    } else {
                        None
                    };
                    let operating_system_version =
                        if !result.os_version.is_empty() && result.os_version != "UNKNOWN" {
                            Some(result.os_version.to_string())
                        } else {
                            None
                        };
                    let device_type = if result.category != "UNKNOWN" {
                        Some(result.category.to_string())
                    } else {
                        None
                    };
                    (
                        browser,
                        browser_version,
                        operating_system,
                        operating_system_version,
                        device_type,
                    )
                } else {
                    (None, None, None, None, None)
                }
            } else {
                (None, None, None, None, None)
            };

        // The session's row, only if it is this project's.
        let session_id_i32 = match config.session_id.as_deref() {
            Some(sess_id) => {
                self.session_row_in_project(config.project_id, sess_id)
                    .await?
            }
            None => None,
        };

        // Look up visitor_id in visitor table, scoped to this project.
        // `visitor` is uniquely keyed on (visitor_id, project_id) — the same
        // visitor_id string can legitimately belong to different projects —
        // so an unscoped lookup would match (and, on the record path,
        // update the `last_seen`/attribution of) another project's visitor
        // row for any client-supplied visitor_id on the keyed ingest path.
        let visitor_row = if let Some(vis_id) = config.visitor_id.as_deref() {
            visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(vis_id))
                .filter(visitor::Column::ProjectId.eq(config.project_id))
                .one(self.db.as_ref())
                .await?
        } else {
            None
        };
        let visitor_found = visitor_row.as_ref().map(|v| v.id);
        // A visitor a traffic filter hid (for example by the referrer it
        // arrived from) keeps an older SDK's samples, which carry no referrer
        // to judge, out of the Speed reports too.
        let mut excluded = config.excluded
            || (!config.referrer_checked && visitor_row.is_some_and(|v| filter_hidden(&v)));
        // Measured before the page view created the visitor's row: create it,
        // so the sample is linked and its late update can find it anywhere.
        // Excluded traffic, datacenter traffic the project excludes included,
        // gets no visitor row from a Speed sample.
        // A new row counts against the project's visitor-creation budget,
        // shared with event ingest (once per visitor id, so this sample and
        // its page view racing the same first visit spend one slot); over
        // it, the sample records unlinked, unless the row appeared since the
        // lookup above (the page view's ingest created it meanwhile).
        let visitor_id_i32 = match (visitor_found, config.visitor_id.as_deref()) {
            (Some(found), _) => Some(found),
            (None, Some(vis_id)) if !excluded && !config.datacenter_excluded => {
                if self
                    .visitor_creation_cap
                    .allow_within(config.visitor_budget, config.project_id, vis_id)
                    .await
                {
                    Some(
                        self.ensure_visitor_row(
                            config.project_id,
                            config.environment_id,
                            vis_id,
                            config.user_agent.as_deref(),
                            config.ip_address_id,
                        )
                        .await?,
                    )
                } else if let Some(created) = visitor::Entity::find()
                    .filter(visitor::Column::VisitorId.eq(vis_id))
                    .filter(visitor::Column::ProjectId.eq(config.project_id))
                    .one(self.db.as_ref())
                    .await?
                {
                    excluded = excluded || (!config.referrer_checked && filter_hidden(&created));
                    Some(created.id)
                } else {
                    tracing::warn!(
                        project_id = config.project_id,
                        "Refusing to create a visitor row for a Speed sample: project is over \
                         its per-minute visitor-creation cap; the sample records with no visitor"
                    );
                    None
                }
            }
            (None, _) => None,
        };
        // The session's row does not exist yet: keep the session the request
        // named, so the page's late update can tell this sample from the
        // visitor's samples of earlier sessions. Only on a sample linked to
        // its visitor: erasing the person deletes it through that link, so
        // the session id is never kept where an erasure cannot reach it. A
        // sample with no visitor (excluded, or over the creation cap) keeps
        // no session id and takes no late update.
        let session_key = match (session_id_i32, visitor_id_i32) {
            (None, Some(_)) => config.session_id.clone(),
            _ => None,
        };

        let metric = performance_metrics::ActiveModel {
            id: sea_orm::NotSet,
            project_id: Set(config.project_id),
            environment_id: Set(config.environment_id),
            deployment_id: Set(config.deployment_id),
            session_id: Set(session_id_i32),
            visitor_id: Set(visitor_id_i32),
            ip_address_id: Set(config.ip_address_id),
            ttfb: Set(config.ttfb),
            lcp: Set(config.lcp),
            fid: Set(config.fid),
            fcp: Set(config.fcp),
            cls: Set(config.cls),
            inp: Set(config.inp),
            recorded_at: Set(chrono::Utc::now()),
            is_crawler: Set(excluded),
            pathname: Set(config.pathname),
            query: Set(config.query),
            host: Set(config.host),
            browser: Set(browser),
            browser_version: Set(browser_version),
            operating_system: Set(operating_system),
            operating_system_version: Set(operating_system_version),
            device_type: Set(device_type),
            screen_width: Set(config.screen_width),
            screen_height: Set(config.screen_height),
            viewport_width: Set(config.viewport_width),
            viewport_height: Set(config.viewport_height),
            language: Set(config.language),
            session_key: Set(session_key),
        };

        metric.insert(self.db.as_ref()).await?;

        Ok(())
    }

    /// Update performance metrics (for late-loading metrics like CLS, INP)
    pub async fn update_performance_metrics(
        &self,
        config: UpdatePerformanceMetricsConfig,
    ) -> Result<(), PerformanceError> {
        info!(
            "Updating late metrics for project: {}, session: {:?}, visitor: {:?}",
            config.project_id, config.session_id, config.visitor_id
        );

        // The session's row, only if it is this project's.
        let session_id_i32 = match config.session_id.as_deref() {
            Some(sess_id) => {
                self.session_row_in_project(config.project_id, sess_id)
                    .await?
            }
            None => None,
        };

        // Look up visitor_id in visitor table, scoped to this project.
        // `visitor` is uniquely keyed on (visitor_id, project_id) — the same
        // visitor_id string can legitimately belong to different projects —
        // so an unscoped lookup would match (and, on the record path,
        // update the `last_seen`/attribution of) another project's visitor
        // row for any client-supplied visitor_id on the keyed ingest path.
        let visitor_id_i32 = if let Some(vis_id) = config.visitor_id.as_deref() {
            visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(vis_id))
                .filter(visitor::Column::ProjectId.eq(config.project_id))
                .one(self.db.as_ref())
                .await?
                .map(|v| v.id)
        } else {
            None
        };

        // The newest sample in scope of this session and visitor. A named
        // session always narrows the search, also when its row does not exist
        // yet: the sample then carries the session as `session_key`. Dropping
        // it would land the update on the visitor's sample of an earlier
        // session.
        let mut query = Self::metrics_in_scope(
            config.project_id,
            config.environment_id,
            config.deployment_id,
        );
        let mut identified = false;
        if let Some(sess_key) = config.session_id.as_deref() {
            let unlinked = performance_metrics::Column::SessionId
                .is_null()
                .and(performance_metrics::Column::SessionKey.eq(sess_key));
            query = query.filter(match session_id_i32 {
                Some(sess_id) => performance_metrics::Column::SessionId
                    .eq(sess_id)
                    .or(unlinked),
                None => unlinked,
            });
            identified = true;
        }
        if config.visitor_id.is_some() {
            // A visitor with no row has no sample: the Speed ingest links every
            // sample it counts to its visitor's row, creating the row.
            let Some(vis_id) = visitor_id_i32 else {
                return Err(PerformanceError::UnattributableUpdate {
                    project_id: config.project_id,
                    session_id: config.session_id,
                    visitor_id: config.visitor_id,
                });
            };
            query = query.filter(performance_metrics::Column::VisitorId.eq(vis_id));
            identified = true;
        }
        // Neither identifies a sample: refuse rather than update the newest
        // row in scope, which belongs to whoever measured last, usually
        // another visitor on another page.
        let found = if identified {
            query.one(self.db.as_ref()).await?
        } else {
            None
        };
        let Some(metric) = found else {
            return Err(PerformanceError::UnattributableUpdate {
                project_id: config.project_id,
                session_id: config.session_id,
                visitor_id: config.visitor_id,
            });
        };

        let mut metric: performance_metrics::ActiveModel = metric.into();

        if let Some(cls_value) = config.cls {
            metric.cls = Set(Some(cls_value));
        }

        if let Some(inp_value) = config.inp {
            metric.inp = Set(Some(inp_value));
        }

        metric.update(self.db.as_ref()).await?;

        Ok(())
    }

    /// Check if performance metrics exist for a project
    pub async fn has_metrics(&self, project_id: i32) -> Result<bool, PerformanceError> {
        info!(
            "Checking if performance metrics exist for project: {}",
            project_id
        );

        let count = performance_metrics::Entity::find()
            .filter(performance_metrics::Column::ProjectId.eq(project_id))
            .count(self.db.as_ref())
            .await?;

        Ok(count > 0)
    }
}

#[cfg(test)]
#[path = "service_db_tests.rs"]
mod db_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_inherit_filter_exclusions_but_not_the_datacenter_one() {
        for name in [
            "rule:referrer",
            "rule:ip",
            "rule:asn",
            "rule:country",
            "spam-referrer",
        ] {
            assert!(hidden_by_inherited_exclusion(Some(name)), "{name}");
        }
        // Left to the read-time hosting check, which follows the setting.
        assert!(!hidden_by_inherited_exclusion(Some(
            temps_analytics_events::services::DATACENTER_CRAWLER_NAME
        )));
        // A bot user agent is not a traffic filter.
        assert!(!hidden_by_inherited_exclusion(Some("Googlebot")));
        assert!(!hidden_by_inherited_exclusion(None));
    }
    use sea_orm::{DatabaseBackend, MockDatabase};

    #[tokio::test]
    async fn test_has_metrics_returns_true_when_metrics_exist() {
        // Create mock database that returns count > 0
        // The count query returns a tuple with the count value
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(5)),
            }]])
            .into_connection();

        let service = PerformanceService::new(Arc::new(db), Arc::default());
        let result = service.has_metrics(1).await;

        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn test_has_metrics_returns_false_when_no_metrics_exist() {
        // Create mock database that returns count = 0
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .into_connection();

        let service = PerformanceService::new(Arc::new(db), Arc::default());
        let result = service.has_metrics(1).await;

        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    fn visitor_model(id: i32, visitor_id: &str) -> visitor::Model {
        let now = chrono::Utc::now();
        visitor::Model {
            id,
            visitor_id: visitor_id.to_string(),
            project_id: 7,
            environment_id: None,
            first_seen: now,
            last_seen: now,
            user_agent: None,
            ip_address_id: None,
            is_crawler: false,
            crawler_name: None,
            custom_data: None,
            has_activity: true,
            first_referrer: None,
            first_referrer_hostname: None,
            first_channel: None,
            first_utm_source: None,
            first_utm_medium: None,
            first_utm_campaign: None,
            user_id: None,
            identity_source: None,
            identified_at: None,
            trait_sources: None,
        }
    }

    fn metric_model(
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> performance_metrics::Model {
        performance_metrics::Model {
            id: 1,
            project_id: 7,
            environment_id,
            deployment_id,
            ttfb: Some(120.0),
            lcp: None,
            fid: None,
            fcp: None,
            cls: None,
            inp: None,
            recorded_at: chrono::Utc::now(),
            ip_address_id: None,
            session_id: None,
            visitor_id: None,
            is_crawler: false,
            pathname: Some("/".to_string()),
            query: None,
            host: Some("app.example.com".to_string()),
            browser: None,
            browser_version: None,
            operating_system: None,
            operating_system_version: None,
            device_type: None,
            screen_width: None,
            screen_height: None,
            viewport_width: None,
            viewport_height: None,
            language: None,
            session_key: None,
        }
    }

    fn record_config(
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> RecordPerformanceMetricsConfig {
        RecordPerformanceMetricsConfig {
            project_id: 7,
            environment_id,
            deployment_id,
            session_id: None,
            visitor_id: None,
            ip_address_id: None,
            ttfb: Some(120.0),
            lcp: None,
            fid: None,
            fcp: None,
            cls: None,
            inp: None,
            pathname: Some("/".to_string()),
            query: None,
            host: Some("app.example.com".to_string()),
            user_agent: None,
            screen_width: None,
            screen_height: None,
            viewport_width: None,
            viewport_height: None,
            language: None,
            excluded: false,
            referrer_checked: true,
            datacenter_excluded: false,
            visitor_budget: VisitorBudget::Client,
        }
    }

    /// Take the transaction log back off a connection the service still holds
    /// a handle to.
    fn transaction_log(
        service: PerformanceService,
        db: Arc<DatabaseConnection>,
    ) -> Vec<sea_orm::Transaction> {
        drop(service);
        match Arc::try_unwrap(db) {
            Ok(conn) => conn.into_transaction_log(),
            Err(_) => panic!("service still holds a connection handle"),
        }
    }

    /// The metric must be written with a NULL scope rather than dropped. Before
    /// ADR-040 both `/speed` handlers early-returned 204 in this case, which
    /// looks like success to the browser SDK while losing every web vital for
    /// a project that has nothing deployed.
    #[tokio::test]
    async fn record_performance_metrics_persists_metric_without_environment_or_deployment() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![metric_model(None, None)]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone(), Arc::default());

        let result = service
            .record_performance_metrics(record_config(None, None))
            .await;

        assert!(result.is_ok(), "unscoped metric must still be recorded");

        let log = transaction_log(service, db);
        let insert = format!(
            "{:?}",
            log.first().expect("an INSERT must have been issued")
        );
        assert!(
            insert.contains("INSERT INTO") && insert.contains("performance_metrics"),
            "expected an insert into performance_metrics, got: {insert}"
        );
        // Explicit NULLs, never the `0` sentinel that would FK-violate.
        assert!(
            insert.contains("Int(None)"),
            "environment_id/deployment_id must be bound as NULL: {insert}"
        );
        assert!(
            !insert.contains("Int(Some(0))"),
            "a `0` sentinel must never be written to an FK column: {insert}"
        );
    }

    /// `= NULL` matches nothing in SQL, so the late CLS/INP update has to look
    /// the row up with `IS NULL` or it can never find the row the insert above
    /// just wrote.
    #[tokio::test]
    async fn update_performance_metrics_matches_null_scope_with_is_null() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![visitor_model(5, "visitor-a")]])
                .append_query_results([vec![metric_model(None, None)]])
                .append_query_results([vec![metric_model(None, None)]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone(), Arc::default());

        let result = service
            .update_performance_metrics(UpdatePerformanceMetricsConfig {
                project_id: 7,
                environment_id: None,
                deployment_id: None,
                session_id: None,
                visitor_id: Some("visitor-a".to_string()),
                cls: Some(0.05),
                inp: None,
            })
            .await;

        assert!(result.is_ok(), "unscoped metric must be updatable");

        let log = transaction_log(service, db);
        let sql = format!(
            "{:?}",
            log.get(1).expect("a metric SELECT must have been issued")
        );
        assert_eq!(
            sql.matches("IS NULL").count(),
            2,
            "both environment_id and deployment_id must be matched with IS NULL, got: {sql}"
        );
    }

    /// The concrete-scope path must keep filtering by equality — the `IS NULL`
    /// branch above must not leak into it and widen the match across
    /// environments.
    #[tokio::test]
    async fn update_performance_metrics_matches_concrete_scope_with_equality() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![visitor_model(5, "visitor-a")]])
                .append_query_results([vec![metric_model(Some(3), Some(11))]])
                .append_query_results([vec![metric_model(Some(3), Some(11))]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone(), Arc::default());

        let result = service
            .update_performance_metrics(UpdatePerformanceMetricsConfig {
                project_id: 7,
                environment_id: Some(3),
                deployment_id: Some(11),
                session_id: None,
                visitor_id: Some("visitor-a".to_string()),
                cls: Some(0.05),
                inp: None,
            })
            .await;

        assert!(result.is_ok());

        let log = transaction_log(service, db);
        let sql = format!(
            "{:?}",
            log.get(1).expect("a metric SELECT must have been issued")
        );
        assert!(
            !sql.contains("IS NULL"),
            "a fully scoped lookup must not fall into the IS NULL branch: {sql}"
        );
        assert!(
            sql.contains("Int(Some(3))") && sql.contains("Int(Some(11))"),
            "the concrete environment/deployment ids must still be bound: {sql}"
        );
    }

    /// A late update that names no session or visitor (a cookieless page
    /// with no Temps cookie, a client that sends no ids) cannot say which
    /// sample it belongs to. It must not land on the newest row in scope,
    /// which is another visitor's sample of another page.
    #[tokio::test]
    async fn update_without_identity_touches_no_sample() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![metric_model(Some(3), Some(11))]])
                .append_query_results([vec![metric_model(Some(3), Some(11))]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone(), Arc::default());

        let result = service
            .update_performance_metrics(UpdatePerformanceMetricsConfig {
                project_id: 7,
                environment_id: Some(3),
                deployment_id: Some(11),
                session_id: None,
                visitor_id: None,
                cls: Some(0.3),
                inp: Some(900.0),
            })
            .await;

        assert!(
            matches!(
                result,
                Err(PerformanceError::UnattributableUpdate { project_id: 7, .. })
            ),
            "an update with no identity must be refused, got {result:?}"
        );
        let log = transaction_log(service, db);
        assert!(
            log.is_empty(),
            "no metric may be read or written for an unattributable update: {log:?}"
        );
    }

    /// Ids that match no session or visitor of the project are no better
    /// than none: dropping the filters would again pick the newest sample.
    #[tokio::test]
    async fn update_whose_ids_match_nothing_touches_no_sample() {
        let empty_sessions: Vec<request_sessions::Model> = Vec::new();
        let empty_visitors: Vec<visitor::Model> = Vec::new();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([empty_sessions])
                .append_query_results([empty_visitors])
                .append_query_results([vec![metric_model(Some(3), Some(11))]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone(), Arc::default());

        let result = service
            .update_performance_metrics(UpdatePerformanceMetricsConfig {
                project_id: 7,
                environment_id: Some(3),
                deployment_id: Some(11),
                session_id: Some("unknown-session".to_string()),
                visitor_id: Some("unknown-visitor".to_string()),
                cls: Some(0.3),
                inp: None,
            })
            .await;

        assert!(
            matches!(result, Err(PerformanceError::UnattributableUpdate { .. })),
            "unknown ids must be refused, got {result:?}"
        );
        let log = transaction_log(service, db);
        assert_eq!(
            log.len(),
            2,
            "only the session and visitor lookups may run: {log:?}"
        );
    }

    /// A late update naming a session whose row does not exist yet looks
    /// only at samples kept under that session: it never drops the session
    /// and takes the visitor's newest sample, which can be an earlier
    /// session's.
    #[tokio::test]
    async fn an_update_naming_an_unsaved_session_keeps_to_that_session() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<request_sessions::Model>::new()])
                .append_query_results([vec![visitor_model(5, "returning-visitor")]])
                .append_query_results([Vec::<performance_metrics::Model>::new()])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone(), Arc::default());

        let result = service
            .update_performance_metrics(UpdatePerformanceMetricsConfig {
                project_id: 7,
                environment_id: None,
                deployment_id: None,
                session_id: Some("new-session".to_string()),
                visitor_id: Some("returning-visitor".to_string()),
                cls: Some(0.2),
                inp: None,
            })
            .await;

        assert!(
            matches!(result, Err(PerformanceError::UnattributableUpdate { .. })),
            "no sample of the new session: refused, got {result:?}"
        );
        let log = transaction_log(service, db);
        let lookup = format!("{:?}", log.get(2).expect("the metric SELECT"));
        assert!(
            lookup.contains(r#"\"session_id\" IS NULL"#)
                && lookup.contains(r#"\"session_key\" = $"#)
                && lookup.contains("new-session"),
            "the lookup keeps to the named session: {lookup}"
        );
        assert_eq!(log.len(), 3, "nothing is written: {log:?}");
    }

    #[test]
    fn test_group_by_sql_parts_reference_valid_aliases() {
        // Every grouping expression must only reference `pm.` (always in
        // FROM) or `ig.` (only when the geo join is requested) — a mismatch
        // here is exactly the "missing FROM-clause entry" class of bug.
        let all = [
            GroupBy::Path,
            GroupBy::Country,
            GroupBy::Region,
            GroupBy::City,
            GroupBy::DeviceType,
            GroupBy::Browser,
            GroupBy::OperatingSystem,
        ];
        for group_by in all {
            let (field, name, needs_geo_join) = group_by.sql_parts();
            assert!(!name.is_empty());
            if field.contains("ig.") {
                assert!(
                    needs_geo_join,
                    "{name} references ig. but does not request the geo join"
                );
            }
            if !needs_geo_join {
                assert!(
                    !field.contains("ig."),
                    "{name} skips the geo join but references ig."
                );
            }
        }
    }

    #[test]
    fn test_build_where_segment_filters() {
        use chrono::Utc;
        let filters = SpeedSegmentFilters {
            filter_path: Some("/pricing".to_string()),
            filter_operating_system: Some("Windows 10".to_string()),
            ..Default::default()
        };
        let (clause, params, needs_geo) = PerformanceService::build_where(
            1,
            Utc::now(),
            Utc::now(),
            Some(2),
            None,
            Some("desktop".to_string()),
            &filters,
            true, // include bots so no geo join is forced by bot exclusion
        );
        assert!(!needs_geo, "pm-only filters must not require the geo join");
        assert!(clause.contains("pm.pathname = $6"));
        assert!(clause.contains("pm.operating_system = $7"));
        assert!(clause.contains("pm.device_type IN ($5)"));
        assert!(!clause.contains("ig."));
        assert_eq!(params.len(), 7);

        let geo_filters = SpeedSegmentFilters {
            filter_country: Some("Spain".to_string()),
            ..Default::default()
        };
        let (clause, params, needs_geo) = PerformanceService::build_where(
            1,
            Utc::now(),
            Utc::now(),
            None,
            None,
            None,
            &geo_filters,
            true,
        );
        assert!(needs_geo, "geo filters must request the geo join");
        assert!(clause.contains("ig.country = $4"));
        assert_eq!(params.len(), 4);
    }

    fn grouped_row(
        group_key: &str,
        events: i64,
    ) -> std::collections::BTreeMap<String, sea_orm::Value> {
        let mut row: std::collections::BTreeMap<String, sea_orm::Value> = [
            (
                "group_key",
                sea_orm::Value::String(Some(Box::new(group_key.to_string()))),
            ),
            ("country_code", sea_orm::Value::String(None)),
            ("lcp", sea_orm::Value::Double(Some(5000.0))),
            ("cls", sea_orm::Value::Double(Some(0.05))),
            ("inp", sea_orm::Value::Double(None)),
            ("fcp", sea_orm::Value::Double(Some(700.0))),
            ("ttfb", sea_orm::Value::Double(Some(19000.0))),
            ("events", sea_orm::Value::BigInt(Some(events))),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect();
        for metric in GROUPED_PERCENTILE_METRICS {
            for (suffix, value) in [("p50", 100.0), ("p75", 200.0), ("p90", 400.0)] {
                // INP had no samples in this group: every percentile is NULL.
                let value = (metric != "inp").then_some(value);
                row.insert(format!("{metric}_{suffix}"), sea_orm::Value::Double(value));
            }
        }
        row
    }

    #[tokio::test]
    async fn grouped_page_metrics_returns_percentiles_next_to_means() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[grouped_row("/compare/vs-other", 45)]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone(), Arc::default());
        let filters = SpeedSegmentFilters {
            filter_path: Some("/compare/vs-other".to_string()),
            ..Default::default()
        };

        let response = service
            .get_grouped_page_metrics(
                chrono::Utc::now(),
                chrono::Utc::now(),
                7,
                None,
                None,
                None,
                &filters,
                true,
                GroupBy::Path,
            )
            .await
            .expect("grouped metrics");

        assert_eq!(response.grouped_by, "path");
        assert_eq!(response.total_events, 45);
        let group = &response.groups[0];
        assert_eq!(group.group_key, "/compare/vs-other");
        // The mean stays where existing clients read it...
        assert_eq!(group.ttfb, Some(19000.0));
        // ...and the robust percentiles sit beside it.
        assert_eq!(group.ttfb_p50, Some(100.0));
        assert_eq!(group.ttfb_p75, Some(200.0));
        assert_eq!(group.ttfb_p90, Some(400.0));
        assert_eq!(group.lcp_p75, Some(200.0));
        assert_eq!(group.cls_p75, Some(200.0));
        assert_eq!(group.fcp_p90, Some(400.0));
        assert_eq!(group.inp, None);
        assert_eq!(group.inp_p75, None);

        let log = transaction_log(service, db);
        let sql = format!("{:?}", log[0]);
        for metric in GROUPED_PERCENTILE_METRICS {
            assert!(
                sql.contains(&format!(
                    "WITHIN GROUP (ORDER BY pm.{metric}) as {metric}_pct"
                )),
                "missing percentile aggregate for {metric}: {sql}"
            );
            assert!(sql.contains(&format!("g.{metric}_pct[2] as {metric}_p75")));
        }
        assert!(
            sql.contains("pm.pathname = $4"),
            "path filter not applied: {sql}"
        );
        assert!(
            sql.contains("/compare/vs-other"),
            "path filter value not bound: {sql}"
        );
    }

    #[test]
    fn grouped_metric_serializes_existing_fields_unchanged() {
        let metric = GroupedPageMetric {
            group_key: "/".to_string(),
            country_code: None,
            lcp: Some(1.0),
            cls: None,
            inp: None,
            fcp: None,
            ttfb: Some(2.0),
            lcp_p50: None,
            lcp_p75: Some(3.0),
            lcp_p90: None,
            cls_p50: None,
            cls_p75: None,
            cls_p90: None,
            inp_p50: None,
            inp_p75: None,
            inp_p90: None,
            fcp_p50: None,
            fcp_p75: None,
            fcp_p90: None,
            ttfb_p50: None,
            ttfb_p75: Some(4.0),
            ttfb_p90: None,
            events: 9,
        };
        let json = serde_json::to_value(&metric).unwrap();
        assert_eq!(json["group_key"], "/");
        assert_eq!(json["lcp"], 1.0);
        assert_eq!(json["ttfb"], 2.0);
        assert_eq!(json["events"], 9);
        assert_eq!(json["lcp_p75"], 3.0);
        assert_eq!(json["ttfb_p75"], 4.0);
        assert!(json["inp_p75"].is_null());
    }

    #[test]
    fn test_build_where_excludes_bots_by_default() {
        use chrono::Utc;
        let (clause, _, needs_geo) = PerformanceService::build_where(
            1,
            Utc::now(),
            Utc::now(),
            None,
            None,
            None,
            &SpeedSegmentFilters::default(),
            false,
        );
        assert!(clause.contains("pm.is_crawler = false"));
        assert!(clause.contains("COALESCE(ig.is_hosting_provider, false) = false"));
        assert!(
            clause.contains("project_analytics_settings pas WHERE pas.project_id = $1"),
            "the hosting exclusion must honour the project's datacenter opt-out: {clause}"
        );
        assert!(needs_geo, "bot exclusion checks ig. and needs the geo join");

        let (clause, _, needs_geo) = PerformanceService::build_where(
            1,
            Utc::now(),
            Utc::now(),
            None,
            None,
            None,
            &SpeedSegmentFilters::default(),
            true,
        );
        assert!(!clause.contains("is_crawler"));
        assert!(!clause.contains("is_hosting_provider"));
        assert!(!needs_geo);
    }

    #[test]
    fn test_group_by_geo_dimensions_join_geolocations() {
        for group_by in [GroupBy::Country, GroupBy::Region, GroupBy::City] {
            let (_, _, needs_geo_join) = group_by.sql_parts();
            assert!(needs_geo_join);
        }
        for group_by in [GroupBy::Path, GroupBy::DeviceType, GroupBy::Browser] {
            let (_, _, needs_geo_join) = group_by.sql_parts();
            assert!(!needs_geo_join);
        }
    }
}
