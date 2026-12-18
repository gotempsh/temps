// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::Result;
use sea_orm::{
    prelude::*, ActiveModelTrait, DatabaseBackend, FromQueryResult, QueryFilter, QueryOrder, Set,
    Statement,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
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

/// How long a sample stored before its visitor row existed stays findable
/// by a late update: about the life of the page that measured it.
const UNLINKED_SAMPLE_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// At most this many such samples are remembered, about 2 MB, so a burst of
/// first visits cannot grow the map without bound; the oldest go first.
const UNLINKED_SAMPLE_CAPACITY: u64 = 20_000;

/// Where a sample was recorded and by whom: project, environment,
/// deployment and the visitor id the request carried (derived from the
/// request for a cookieless project).
type UnlinkedSampleKey = (i32, Option<i32>, Option<i32>, String);

/// A sample stored before its visitor or session row existed.
#[derive(Debug, Clone)]
struct UnlinkedSample {
    id: i32,
    recorded_at: UtcDateTime,
    /// The session id the sample was recorded with, which a late update has
    /// to name too.
    session_id: Option<String>,
}

pub struct PerformanceService {
    db: Arc<DatabaseConnection>,
    /// The newest sample of each visitor stored without its visitor or
    /// session row. A first page's sample can be stored before the page
    /// view's ingest creates those rows, leaving a foreign key NULL; the late
    /// CLS/INP update then finds it here by the same scope and visitor id,
    /// provided it names the same session.
    unlinked_samples: moka::future::Cache<UnlinkedSampleKey, UnlinkedSample>,
}

impl PerformanceService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            unlinked_samples: moka::future::Cache::builder()
                .max_capacity(UNLINKED_SAMPLE_CAPACITY)
                .time_to_live(UNLINKED_SAMPLE_TTL)
                .build(),
        }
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

        let session_key = config.session_id.clone();
        // Look up session_id in request_sessions table
        let session_id_i32 = if let Some(sess_id) = config.session_id {
            request_sessions::Entity::find()
                .filter(request_sessions::Column::SessionId.eq(&sess_id))
                .one(self.db.as_ref())
                .await?
                .map(|s| s.id)
        } else {
            None
        };

        // Look up visitor_id in visitor table, scoped to this project.
        // `visitor` is uniquely keyed on (visitor_id, project_id) — the same
        // visitor_id string can legitimately belong to different projects —
        // so an unscoped lookup would match (and, on the record path,
        // update the `last_seen`/attribution of) another project's visitor
        // row for any client-supplied visitor_id on the keyed ingest path.
        let visitor_key = config.visitor_id.clone();
        let visitor_row = if let Some(vis_id) = config.visitor_id {
            visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(&vis_id))
                .filter(visitor::Column::ProjectId.eq(config.project_id))
                .one(self.db.as_ref())
                .await?
        } else {
            None
        };
        let visitor_id_i32 = visitor_row.as_ref().map(|v| v.id);
        // A visitor a traffic filter hid (for example by the referrer it
        // arrived from) keeps an older SDK's samples, which carry no referrer
        // to judge, out of the Speed reports too.
        let excluded = config.excluded
            || (!config.referrer_checked && visitor_row.is_some_and(|v| filter_hidden(&v)));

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
        };

        let inserted = metric.insert(self.db.as_ref()).await?;

        // Stored before the page view created the visitor's or the session's
        // row: remember it under its scope and visitor id, so the late update
        // can still find it. Concurrent inserts can finish out of order, so
        // an entry is only replaced by a newer sample.
        let session_unlinked = session_key.is_some() && session_id_i32.is_none();
        if let (true, Some(visitor)) = (visitor_id_i32.is_none() || session_unlinked, visitor_key) {
            let sample = UnlinkedSample {
                id: inserted.id,
                recorded_at: inserted.recorded_at,
                session_id: session_key,
            };
            self.unlinked_samples
                .entry((
                    config.project_id,
                    config.environment_id,
                    config.deployment_id,
                    visitor,
                ))
                .and_compute_with(|existing| {
                    let op = match existing {
                        Some(entry) if entry.value().recorded_at > sample.recorded_at => {
                            moka::ops::compute::Op::Nop
                        }
                        _ => moka::ops::compute::Op::Put(sample),
                    };
                    std::future::ready(op)
                })
                .await;
        }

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

        // Look up session_id in request_sessions table
        let session_id_i32 = if let Some(sess_id) = config.session_id.as_deref() {
            request_sessions::Entity::find()
                .filter(request_sessions::Column::SessionId.eq(sess_id))
                .one(self.db.as_ref())
                .await?
                .map(|s| s.id)
        } else {
            None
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

        // The newest sample linked to this session or visitor.
        let linked = if session_id_i32.is_some() || visitor_id_i32.is_some() {
            let mut query = Self::metrics_in_scope(
                config.project_id,
                config.environment_id,
                config.deployment_id,
            );
            if let Some(sess_id) = session_id_i32 {
                query = query.filter(performance_metrics::Column::SessionId.eq(sess_id));
            }
            if let Some(vis_id) = visitor_id_i32 {
                query = query.filter(performance_metrics::Column::VisitorId.eq(vis_id));
            }
            query.one(self.db.as_ref()).await?
        } else {
            None
        };

        // The visitor's newest sample stored before its rows existed, in this
        // scope. One recorded with a session counts only for an update that
        // names the same session.
        let unlinked_id = match config.visitor_id.as_deref() {
            Some(visitor) => self
                .unlinked_samples
                .get(&(
                    config.project_id,
                    config.environment_id,
                    config.deployment_id,
                    visitor.to_string(),
                ))
                .await
                .filter(|sample| {
                    sample.session_id.is_none() || sample.session_id == config.session_id
                })
                .map(|sample| sample.id),
            None => None,
        };
        let unlinked = match unlinked_id {
            Some(sample_id) => {
                Self::metrics_in_scope(
                    config.project_id,
                    config.environment_id,
                    config.deployment_id,
                )
                .filter(performance_metrics::Column::Id.eq(sample_id))
                .one(self.db.as_ref())
                .await?
            }
            None => None,
        };

        // Neither identifies a sample: refuse rather than update the newest
        // row in scope, which belongs to whoever measured last, usually
        // another visitor on another page.
        let metric = match (linked, unlinked) {
            (Some(linked), Some(unlinked)) if unlinked.recorded_at > linked.recorded_at => unlinked,
            (Some(linked), _) => linked,
            (None, Some(unlinked)) => unlinked,
            (None, None) => {
                return Err(PerformanceError::UnattributableUpdate {
                    project_id: config.project_id,
                    session_id: config.session_id,
                    visitor_id: config.visitor_id,
                })
            }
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

        let service = PerformanceService::new(Arc::new(db));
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

        let service = PerformanceService::new(Arc::new(db));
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
        let service = PerformanceService::new(db.clone());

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
        let service = PerformanceService::new(db.clone());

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
        let service = PerformanceService::new(db.clone());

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
        let service = PerformanceService::new(db.clone());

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
        let service = PerformanceService::new(db.clone());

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

    fn sample(id: i32, environment_id: Option<i32>, age_secs: i64) -> performance_metrics::Model {
        performance_metrics::Model {
            id,
            recorded_at: chrono::Utc::now() - chrono::Duration::seconds(age_secs),
            ..metric_model(environment_id, None)
        }
    }

    fn no_sessions() -> Vec<request_sessions::Model> {
        Vec::new()
    }

    fn no_visitors() -> Vec<visitor::Model> {
        Vec::new()
    }

    fn unlinked_record(
        environment_id: Option<i32>,
        session_id: Option<&str>,
    ) -> RecordPerformanceMetricsConfig {
        RecordPerformanceMetricsConfig {
            visitor_id: Some("visitor-before-page-view".to_string()),
            session_id: session_id.map(str::to_string),
            ..record_config(environment_id, None)
        }
    }

    fn late_update(
        environment_id: Option<i32>,
        session_id: Option<&str>,
    ) -> UpdatePerformanceMetricsConfig {
        UpdatePerformanceMetricsConfig {
            project_id: 7,
            environment_id,
            deployment_id: None,
            session_id: session_id.map(str::to_string),
            visitor_id: Some("visitor-before-page-view".to_string()),
            cls: Some(0.2),
            inp: None,
        }
    }

    /// The metric SELECT that picks a remembered sample by its id.
    fn sample_lookup(log: &[sea_orm::Transaction]) -> String {
        log.iter()
            .map(|entry| format!("{entry:?}"))
            .find(|sql| sql.contains(r#"\"performance_metrics\".\"id\" = $"#))
            .unwrap_or_else(|| panic!("the remembered sample must be looked up by id: {log:?}"))
    }

    /// A sample remembered in one environment is not replaced by the same
    /// visitor's sample in another: each scope keeps its own, and an update
    /// through the first scope still finds the first sample.
    #[tokio::test]
    async fn an_unlinked_sample_is_remembered_per_scope() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Record in environment 3, then in environment 4.
                .append_query_results([no_visitors()])
                .append_query_results([vec![sample(11, Some(3), 5)]])
                .append_query_results([no_visitors()])
                .append_query_results([vec![sample(12, Some(4), 0)]])
                // Late update through environment 3.
                .append_query_results([no_visitors()])
                .append_query_results([vec![sample(11, Some(3), 5)]])
                .append_query_results([vec![sample(11, Some(3), 5)]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone());
        service
            .record_performance_metrics(unlinked_record(Some(3), None))
            .await
            .unwrap();
        service
            .record_performance_metrics(unlinked_record(Some(4), None))
            .await
            .unwrap();

        let result = service
            .update_performance_metrics(late_update(Some(3), None))
            .await;
        assert!(
            result.is_ok(),
            "the first scope's sample must be found: {result:?}"
        );
        let lookup = sample_lookup(&transaction_log(service, db));
        assert!(
            lookup.contains("Int(Some(11))") && lookup.contains("Int(Some(3))"),
            "environment 3's sample, in environment 3: {lookup}"
        );
    }

    /// Two samples of one visitor can finish inserting out of order. The
    /// remembered one stays the newer, whichever finished last.
    #[tokio::test]
    async fn an_older_sample_finishing_last_does_not_replace_a_newer_one() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([no_visitors()])
                .append_query_results([vec![sample(21, None, 0)]])
                .append_query_results([no_visitors()])
                .append_query_results([vec![sample(20, None, 30)]])
                .append_query_results([no_visitors()])
                .append_query_results([vec![sample(21, None, 0)]])
                .append_query_results([vec![sample(21, None, 0)]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone());
        service
            .record_performance_metrics(unlinked_record(None, None))
            .await
            .unwrap();
        service
            .record_performance_metrics(unlinked_record(None, None))
            .await
            .unwrap();

        service
            .update_performance_metrics(late_update(None, None))
            .await
            .expect("the newer sample must be found");
        let lookup = sample_lookup(&transaction_log(service, db));
        assert!(
            lookup.contains("Int(Some(21))"),
            "the newer sample: {lookup}"
        );
    }

    /// A sample recorded with a session is found only by an update naming
    /// that session, even when neither session row exists yet. It is also
    /// remembered when only its session row was missing.
    #[tokio::test]
    async fn a_remembered_sample_needs_the_session_it_was_recorded_with() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Record with session S1: the session row is missing, the
                // visitor row exists.
                .append_query_results([no_sessions()])
                .append_query_results([vec![visitor_model(5, "visitor-before-page-view")]])
                .append_query_results([vec![sample(31, None, 0)]])
                // Update naming S2: no session row, visitor row 5; the
                // linked lookup finds nothing and the remembered sample is
                // refused.
                .append_query_results([no_sessions()])
                .append_query_results([vec![visitor_model(5, "visitor-before-page-view")]])
                .append_query_results([Vec::<performance_metrics::Model>::new()])
                // Update naming S1: the remembered sample is accepted.
                .append_query_results([no_sessions()])
                .append_query_results([vec![visitor_model(5, "visitor-before-page-view")]])
                .append_query_results([Vec::<performance_metrics::Model>::new()])
                .append_query_results([vec![sample(31, None, 0)]])
                .append_query_results([vec![sample(31, None, 0)]])
                .into_connection(),
        );
        let service = PerformanceService::new(db.clone());
        service
            .record_performance_metrics(unlinked_record(None, Some("session-one")))
            .await
            .unwrap();

        let other = service
            .update_performance_metrics(late_update(None, Some("session-two")))
            .await;
        assert!(
            matches!(other, Err(PerformanceError::UnattributableUpdate { .. })),
            "another session must not take the sample: {other:?}"
        );
        service
            .update_performance_metrics(late_update(None, Some("session-one")))
            .await
            .expect("the recording session finds its sample");
        let lookup = sample_lookup(&transaction_log(service, db));
        assert!(lookup.contains("Int(Some(31))"), "{lookup}");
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
        let service = PerformanceService::new(db.clone());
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
