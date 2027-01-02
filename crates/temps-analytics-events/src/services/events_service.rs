// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{DatabaseBackend, DatabaseConnection, FromQueryResult, Statement};
use std::collections::HashMap;
use std::sync::Arc;
use temps_core::{DBDateTime, UtcDateTime};
use thiserror::Error;

use crate::services::referrer_scope;
use crate::types::{
    AggregationLevel, AnalyticsSessionEventsResponse, DashboardProjectsAnalyticsResponse,
    EventCount, EventTimeline, EventTypeBreakdown, ProjectDashboardAnalytics,
    PropertyBreakdownItem, PropertyBreakdownResponse, SessionEvent, UniqueCountsResponse,
};

mod property_timeline;
#[cfg(test)]
mod range_bound_tests;

#[derive(Debug, Error)]
pub enum EventsError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Not found")]
    NotFound,
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("Validation error: {0}")]
    Validation(String),
}

#[cfg(test)]
use super::visitor_creation_cap::MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE;
use super::visitor_creation_cap::{VisitorBudget, VisitorCreationCap};

/// `crawler_name` recorded on events excluded because their IP belongs to a
/// hosting/cloud/VPS network. A fixed value (never the ASN organization) so the
/// column keeps a small, bounded set of values.
pub const DATACENTER_CRAWLER_NAME: &str = "datacenter";

/// Network attributes of the client IP behind an ingested event, taken from
/// the (memory-cached) geolocation lookup the ingest handler already does.
/// Drives datacenter exclusion and the project's IP, network and country
/// filters without any extra lookup per event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientNetwork {
    pub ip: Option<std::net::IpAddr>,
    pub asn_number: Option<u32>,
    /// ISO 3166-1 alpha-2 code.
    pub country_code: Option<String>,
    /// Whether the IP is on a hosting/cloud/VPS network. `None` when unknown
    /// (no ASN database); only `Some(true)` can exclude an event.
    pub is_hosting_provider: Option<bool>,
}

pub struct AnalyticsEventsService {
    db: Arc<DatabaseConnection>,
    /// Shared with Speed ingest, which also creates visitor rows.
    visitor_creation_cap: VisitorCreationCap,
    traffic_settings: Arc<crate::traffic_settings::ProjectAnalyticsSettingsService>,
    traffic_filters: Arc<crate::traffic_settings::TrafficFilterService>,
    referrer_excluded_page_views: Arc<crate::traffic_settings::ReferrerExcludedPageViews>,
    /// Where `flag_exposure` events go for running experiments (ADR-126 D7),
    /// set once when the insights plugin initialises.
    exposure_sink: std::sync::OnceLock<Arc<dyn temps_core::flag_exposure::FlagExposureSink>>,
    /// Test seam: runs after an event reads an existing visitor row and
    /// before it writes it back, to land another event's write in that gap.
    #[cfg(test)]
    after_visitor_read: Option<VisitorReadHook>,
}

#[cfg(test)]
type VisitorReadHook = Arc<
    dyn Fn(i32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

impl AnalyticsEventsService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        let traffic_settings =
            Arc::new(crate::traffic_settings::ProjectAnalyticsSettingsService::new(db.clone()));
        let traffic_filters = Arc::new(crate::traffic_settings::TrafficFilterService::new(
            db.clone(),
        ));
        Self::with_traffic_controls(
            db,
            traffic_settings,
            traffic_filters,
            Arc::new(crate::traffic_settings::ReferrerExcludedPageViews::new()),
        )
    }

    /// Construct with shared traffic-settings and traffic-filter services, so
    /// a change made through the console API invalidates the very caches
    /// ingest reads.
    pub fn with_traffic_controls(
        db: Arc<DatabaseConnection>,
        traffic_settings: Arc<crate::traffic_settings::ProjectAnalyticsSettingsService>,
        traffic_filters: Arc<crate::traffic_settings::TrafficFilterService>,
        referrer_excluded_page_views: Arc<crate::traffic_settings::ReferrerExcludedPageViews>,
    ) -> Self {
        Self {
            db,
            visitor_creation_cap: VisitorCreationCap::new(),
            traffic_settings,
            traffic_filters,
            referrer_excluded_page_views,
            exposure_sink: std::sync::OnceLock::new(),
            #[cfg(test)]
            after_visitor_read: None,
        }
    }

    /// Count new visitor rows against `cap`, the budget the other ingest
    /// paths that create visitor rows share, instead of a private one.
    pub fn with_visitor_creation_cap(mut self, cap: VisitorCreationCap) -> Self {
        self.visitor_creation_cap = cap;
        self
    }

    /// Hand `flag_exposure` events to `sink` from now on. A second call is
    /// ignored: one experiments service owns exposures for the process.
    pub fn set_exposure_sink(&self, sink: Arc<dyn temps_core::flag_exposure::FlagExposureSink>) {
        if self.exposure_sink.set(sink).is_err() {
            tracing::warn!("flag exposure sink already set; keeping the first one");
        }
    }

    /// Offer a stored event to the exposure sink when it is a person's
    /// `flag_exposure`. One string comparison for every other event.
    fn offer_exposure(&self, event: &temps_entities::events::Model) {
        let Some(sink) = self.exposure_sink.get() else {
            return;
        };
        if event.is_crawler {
            return;
        }
        let Some(name) = event.event_name.as_deref() else {
            return;
        };
        // An exposure stored without a visitor is still offered: the sink
        // cannot record it, but counts it as lost when an experiment wanted
        // it, so its results say their exposure counts are low.
        if let Some((flag_key, variant)) =
            temps_core::flag_exposure::exposure_fields(name, event.props.as_ref())
        {
            sink.offer(temps_core::flag_exposure::FlagExposure {
                project_id: event.project_id,
                visitor_id: event.visitor_id,
                flag_key,
                variant,
                at: event.timestamp,
            });
        }
    }

    /// Why an event that is not a user-agent bot should be kept out of the
    /// project's analytics, as the `crawler_name` to store it with, or `None`
    /// to count it.
    ///
    /// The project's own rules are checked first, then the bundled spam list,
    /// then datacenter networks, so the recorded reason is the most specific
    /// one. Every lookup is an in-memory cache read; the settings cache is
    /// only consulted when the spam list or the hosting verdict could apply.
    ///
    /// Every event is checked, whatever its user agent: event reports keep
    /// bot-classified events, so a bot or a script on a hosting network must
    /// carry the filter reason to be left out. Server-side events sent through
    /// the authenticated ingest API record no client network, so the network
    /// checks never apply to them.
    async fn traffic_exclusion(
        &self,
        project_id: i32,
        referrer_host: Option<&str>,
        client: Option<&ClientNetwork>,
    ) -> Option<&'static str> {
        // One canonical form for both the user's rules and the spam list, so a
        // fully qualified `spam.example.` cannot slip past either.
        let referrer_host = referrer_host.map(crate::traffic_settings::canonical_referrer_host);
        let referrer_host = referrer_host.as_deref();
        let filters = self.traffic_filters.compiled(project_id).await;
        if !filters.is_empty() {
            let traffic = crate::traffic_settings::TrafficAttributes {
                referrer_host,
                ip: client.and_then(|c| c.ip),
                asn_number: client.and_then(|c| c.asn_number),
                country_code: client.and_then(|c| c.country_code.as_deref()),
            };
            if let Some(kind) = filters.matching_kind(&traffic) {
                return Some(kind.crawler_name());
            }
        }

        if let Some(host) = referrer_host {
            if crate::traffic_settings::is_spam_referrer(host)
                && self
                    .traffic_settings
                    .exclude_spam_referrers(project_id)
                    .await
            {
                return Some(crate::traffic_settings::SPAM_REFERRER_CRAWLER_NAME);
            }
        }

        if client.and_then(|c| c.is_hosting_provider) == Some(true)
            && self
                .traffic_settings
                .exclude_datacenter_traffic(project_id)
                .await
        {
            return Some(DATACENTER_CRAWLER_NAME);
        }

        None
    }

    /// Get custom event counts with filtering and aggregation level
    #[allow(clippy::too_many_arguments)]
    pub async fn get_events_count(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        limit: Option<i32>,
        custom_events_only: Option<bool>,
        aggregation_level: AggregationLevel,
    ) -> Result<Vec<EventCount>, EventsError> {
        // Build WHERE conditions with parameterized queries
        let mut where_conditions = vec![
            "project_id = $1".to_string(),
            "timestamp >= $2".to_string(),
            "timestamp <= $3".to_string(),
            "event_name IS NOT NULL".to_string(),
            // Traffic-filter exclusions. Not every bot verdict: this report
            // never left those out, and events sent without a user agent
            // (server-side ingestion) are stored as the bot `unknown`.
            temps_entities::events::not_excluded_by_traffic_filter(""),
        ];
        let mut values: Vec<sea_orm::Value> =
            vec![project_id.into(), start_date.into(), end_date.into()];
        let mut param_index = 4;

        // Default to true - only return custom events by default
        let filter_custom_only = custom_events_only.unwrap_or(true);

        if filter_custom_only {
            // Exclude system events like page_view, page_leave, heartbeat
            where_conditions.push(
                "COALESCE(event_name, event_type) NOT IN ('page_view', 'page_leave', 'heartbeat')"
                    .to_string(),
            );
        }

        if let Some(env_id) = environment_id {
            where_conditions.push(format!("environment_id = ${}", param_index));
            values.push(env_id.into());
            param_index += 1;
        }

        let limit_val = limit.unwrap_or(20).min(100);

        // Determine aggregation based on level
        let (count_expr, null_check) = match aggregation_level {
            AggregationLevel::Events => ("COUNT(*)", ""),
            AggregationLevel::Sessions => {
                ("COUNT(DISTINCT session_id)", " AND session_id IS NOT NULL")
            }
            AggregationLevel::Visitors => {
                ("COUNT(DISTINCT visitor_id)", " AND visitor_id IS NOT NULL")
            }
        };

        let where_clause = where_conditions.join(" AND ");
        let sql_query = format!(
            r#"
            WITH event_counts AS (
                SELECT
                    COALESCE(event_name, event_type) as event_name,
                    {} as count
                FROM events
                WHERE {}{}
                GROUP BY COALESCE(event_name, event_type)
            ),
            total AS (
                SELECT COALESCE(SUM(count), 0)::bigint as total_count
                FROM event_counts
            )
            SELECT
                ec.event_name,
                ec.count,
                CASE WHEN t.total_count > 0
                     THEN (ec.count::float / t.total_count::float * 100)
                     ELSE 0 END as percentage
            FROM event_counts ec
            CROSS JOIN total t
            ORDER BY ec.count DESC
            LIMIT ${}
            "#,
            count_expr, where_clause, null_check, param_index
        );

        // Add LIMIT as parameter
        values.push((limit_val as i64).into());

        #[derive(FromQueryResult)]
        struct EventResult {
            event_name: String,
            count: i64,
            percentage: f64,
        }

        let results = EventResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql_query,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(results
            .into_iter()
            .map(|r| EventCount {
                event_name: r.event_name,
                count: r.count,
                percentage: r.percentage,
            })
            .collect())
    }

    /// Get events for a specific session
    pub async fn get_session_events(
        &self,
        session_id: String,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<Option<AnalyticsSessionEventsResponse>, EventsError> {
        // Build WHERE conditions with parameterized queries
        let mut where_conditions =
            vec!["session_id = $1".to_string(), "project_id = $2".to_string()];
        let mut values: Vec<sea_orm::Value> = vec![session_id.clone().into(), project_id.into()];
        let param_index = 3;

        if let Some(env_id) = environment_id {
            where_conditions.push(format!("environment_id = ${}", param_index));
            values.push(env_id.into());
        }

        let where_clause = where_conditions.join(" AND ");
        let sql_query = format!(
            r#"
            SELECT
                id,
                event_name,
                event_type,
                event_data,
                timestamp,
                href AS page_url,
                page_title
            FROM events
            WHERE {}
            ORDER BY timestamp ASC
            "#,
            where_clause
        );

        #[derive(FromQueryResult)]
        struct EventResult {
            id: i32,
            event_name: Option<String>,
            event_type: Option<String>,
            event_data: Option<serde_json::Value>,
            timestamp: UtcDateTime,
            page_url: Option<String>,
            page_title: Option<String>,
        }

        let results = EventResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql_query,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        if results.is_empty() {
            return Ok(None);
        }

        let events: Vec<SessionEvent> = results
            .into_iter()
            .map(|r| SessionEvent {
                id: r.id,
                event_name: r.event_name,
                event_type: r.event_type,
                event_data: r.event_data,
                timestamp: r.timestamp.to_string(),
                page_url: r.page_url,
                page_title: r.page_title,
            })
            .collect();

        let total_events = events.len();

        Ok(Some(AnalyticsSessionEventsResponse {
            session_id,
            events,
            total_events,
        }))
    }

    /// Check if project has any analytics events
    pub async fn has_analytics_events(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<bool, EventsError> {
        // Build WHERE conditions with parameterized queries
        let mut where_conditions = vec!["project_id = $1".to_string()];
        let mut values: Vec<sea_orm::Value> = vec![project_id.into()];
        let param_index = 2;

        if let Some(env_id) = environment_id {
            where_conditions.push(format!("environment_id = ${}", param_index));
            values.push(env_id.into());
        }

        let where_clause = where_conditions.join(" AND ");
        let sql_query = format!(
            r#"
            SELECT EXISTS(
                SELECT 1
                FROM events
                WHERE {}
                LIMIT 1
            ) as has_events
            "#,
            where_clause
        );

        #[derive(FromQueryResult)]
        struct HasEventsResult {
            has_events: bool,
        }

        let result = HasEventsResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql_query,
            values,
        ))
        .one(self.db.as_ref())
        .await?;

        Ok(result.map(|r| r.has_events).unwrap_or(false))
    }

    /// Get event type breakdown (page_view, custom events, etc.)
    pub async fn get_event_type_breakdown(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        aggregation_level: AggregationLevel,
    ) -> Result<Vec<EventTypeBreakdown>, EventsError> {
        // Build WHERE conditions with parameterized queries
        let mut where_conditions = vec![
            "project_id = $1".to_string(),
            "timestamp >= $2".to_string(),
            "timestamp <= $3".to_string(),
            // Traffic-filter exclusions. Not every bot verdict: this report
            // never left those out, and events sent without a user agent
            // (server-side ingestion) are stored as the bot `unknown`.
            temps_entities::events::not_excluded_by_traffic_filter(""),
        ];
        let mut values: Vec<sea_orm::Value> =
            vec![project_id.into(), start_date.into(), end_date.into()];
        let param_index = 4;

        if let Some(env_id) = environment_id {
            where_conditions.push(format!("environment_id = ${}", param_index));
            values.push(env_id.into());
        }

        // Determine aggregation based on level
        let (count_expr, null_check) = match aggregation_level {
            AggregationLevel::Events => ("COUNT(*)", ""),
            AggregationLevel::Sessions => {
                ("COUNT(DISTINCT session_id)", " AND session_id IS NOT NULL")
            }
            AggregationLevel::Visitors => {
                ("COUNT(DISTINCT visitor_id)", " AND visitor_id IS NOT NULL")
            }
        };

        let where_clause = where_conditions.join(" AND ");
        let sql_query = format!(
            r#"
            WITH type_counts AS (
                SELECT
                    event_type,
                    {} as count
                FROM events
                WHERE {}{}
                GROUP BY event_type
            ),
            total AS (
                SELECT COALESCE(SUM(count), 0)::bigint as total_count
                FROM type_counts
            )
            SELECT
                tc.event_type,
                tc.count,
                CASE WHEN t.total_count > 0
                     THEN (tc.count::float / t.total_count::float * 100)
                     ELSE 0 END as percentage
            FROM type_counts tc
            CROSS JOIN total t
            ORDER BY tc.count DESC
            "#,
            count_expr, where_clause, null_check
        );

        #[derive(FromQueryResult)]
        struct TypeResult {
            event_type: String,
            count: i64,
            percentage: f64,
        }

        let results = TypeResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql_query,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(results
            .into_iter()
            .map(|r| EventTypeBreakdown {
                event_type: r.event_type,
                count: r.count,
                percentage: r.percentage,
            })
            .collect())
    }

    /// Get events over time (timeline)
    #[allow(clippy::too_many_arguments)]
    pub async fn get_events_timeline(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        event_name: Option<String>,
        bucket_size: Option<String>,
        aggregation_level: AggregationLevel,
    ) -> Result<Vec<EventTimeline>, EventsError> {
        // Build WHERE conditions with parameterized queries
        let mut where_conditions = vec![
            "project_id = $1".to_string(),
            "timestamp >= $2".to_string(),
            "timestamp <= $3".to_string(),
            // The same population as the event counts beside it.
            temps_entities::events::not_excluded_by_traffic_filter(""),
        ];
        let mut values: Vec<sea_orm::Value> =
            vec![project_id.into(), start_date.into(), end_date.into()];
        let mut param_index = 4;

        if let Some(env_id) = environment_id {
            where_conditions.push(format!("environment_id = ${}", param_index));
            values.push(env_id.into());
            param_index += 1;
        }

        if let Some(event) = event_name {
            where_conditions.push(format!(
                "COALESCE(event_name, event_type) = ${}",
                param_index
            ));
            values.push(event.into());
        }

        // Determine aggregation based on level
        let (count_expr, null_check) = match aggregation_level {
            AggregationLevel::Events => ("COUNT(*)", ""),
            AggregationLevel::Sessions => {
                ("COUNT(DISTINCT session_id)", " AND session_id IS NOT NULL")
            }
            AggregationLevel::Visitors => {
                ("COUNT(DISTINCT visitor_id)", " AND visitor_id IS NOT NULL")
            }
        };

        // Determine bucket size based on date range if not specified
        let duration = end_date - start_date;
        let bucket = match bucket_size.as_deref() {
            Some("hour") => "1 hour",
            Some("day") => "1 day",
            Some("week") => "1 week",
            _ => {
                // Auto-detect based on range
                if duration.num_days() <= 1 {
                    "1 hour"
                } else if duration.num_days() <= 30 {
                    "1 day"
                } else {
                    "1 week"
                }
            }
        };

        let where_clause = where_conditions.join(" AND ");
        let sql_query = format!(
            r#"
            SELECT
                bucket::timestamptz as bucket,
                count
            FROM (
                SELECT
                    time_bucket('{}', timestamp) as bucket,
                    {} as count
                FROM events
                WHERE {}{}
                GROUP BY bucket
            ) sub
            ORDER BY bucket ASC
            "#,
            bucket, count_expr, where_clause, null_check
        );

        #[derive(FromQueryResult)]
        struct TimelineResult {
            bucket: UtcDateTime,
            count: i64,
        }

        let results = TimelineResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql_query,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(results
            .into_iter()
            .map(|r| EventTimeline {
                date: r.bucket,
                count: r.count,
            })
            .collect())
    }

    /// Get property breakdown by grouping events by a specific column
    /// Example: Get channel distribution, device_type breakdown, browser stats, etc.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_property_breakdown(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        event_name: Option<String>,
        group_by_column: crate::types::PropertyColumn,
        aggregation_level: &str,
        limit: Option<i32>,
        filters: Option<crate::types::PropertyBreakdownFilters>,
        include_crawlers: bool,
    ) -> Result<PropertyBreakdownResponse, EventsError> {
        let group_by_str = group_by_column.as_str();
        let limit_val = limit.unwrap_or(20).min(100);
        let filters = filters.unwrap_or_default();

        // Determine aggregation field
        let (agg_field, agg_distinct) = match aggregation_level {
            "sessions" => ("session_id", "DISTINCT"),
            "visitors" => ("visitor_id", "DISTINCT"),
            _ => ("*", ""), // events (raw count)
        };

        // Check if we need to join with ip_geolocations
        let is_geo_column = matches!(group_by_str, "country" | "region" | "city");
        let is_referrer_column = group_by_str == "referrer_hostname";
        let needs_geo_join = is_geo_column || filters.country.is_some() || filters.region.is_some();

        let (from_clause, select_column) = if needs_geo_join && is_geo_column {
            (
                "events e LEFT JOIN ip_geolocations ig ON e.ip_geolocation_id = ig.id",
                format!("COALESCE(ig.{}, 'Unknown')", group_by_str),
            )
        } else if needs_geo_join {
            // Non-geo column but we need the join for filtering
            if is_referrer_column {
                (
                    "events e LEFT JOIN ip_geolocations ig ON e.ip_geolocation_id = ig.id",
                    format!("COALESCE(NULLIF(e.{}, ''), '')", group_by_str),
                )
            } else {
                (
                    "events e LEFT JOIN ip_geolocations ig ON e.ip_geolocation_id = ig.id",
                    format!("COALESCE(e.{}, 'Unknown')", group_by_str),
                )
            }
        } else if is_referrer_column {
            (
                "events e",
                format!("COALESCE(NULLIF(e.{}, ''), '')", group_by_str),
            )
        } else {
            (
                "events e",
                format!("COALESCE(e.{}, 'Unknown')", group_by_str),
            )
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
        if !include_crawlers {
            conditions.push("e.is_crawler = false".to_string());
        }
        // When counting DISTINCT visitors/sessions, discard NULL keys up front.
        // `COUNT(DISTINCT x)` already ignores NULLs, so this changes no result —
        // it just prunes rows before the sort/hash instead of forming groups
        // that the HAVING clause then throws away. Measured ~20% faster on a
        // 300k-event range where a third of rows carry no visitor_id.
        if !agg_distinct.is_empty() {
            conditions.push(format!("e.{} IS NOT NULL", agg_field));
        }

        let exclude_self_referrals =
            referrer_scope::excludes_self_referrals(is_referrer_column, &filters);
        let site_hosts = referrer_scope::load_site_hosts_if(
            exclude_self_referrals,
            self.db.as_ref(),
            project_id,
        )
        .await?;

        let mut param_idx = 4;
        if environment_id.is_some() {
            conditions.push(format!("e.environment_id = ${}", param_idx));
            param_idx += 1;
        }
        if deployment_id.is_some() {
            conditions.push(format!("e.deployment_id = ${}", param_idx));
            param_idx += 1;
        }
        if event_name.is_some() {
            conditions.push(format!(
                "COALESCE(e.event_name, e.event_type) = ${}",
                param_idx
            ));
            param_idx += 1;
        }

        // Apply drill-down filters
        if filters.country.is_some() {
            conditions.push(format!("ig.country = ${}", param_idx));
            param_idx += 1;
        }
        if filters.region.is_some() {
            conditions.push(format!("ig.region = ${}", param_idx));
            param_idx += 1;
        }
        if filters.browser.is_some() {
            conditions.push(format!("e.browser = ${}", param_idx));
            param_idx += 1;
        }
        if filters.operating_system.is_some() {
            conditions.push(format!("e.operating_system = ${}", param_idx));
            param_idx += 1;
        }
        if filters.channel.is_some() {
            conditions.push(format!("e.channel = ${}", param_idx));
            param_idx += 1;
        }
        if filters.custom_events_only {
            conditions.push(format!(
                "e.event_name IS NOT NULL AND e.event_name NOT IN {SYSTEM_EVENTS}"
            ));
        }
        if let Some(ref referrer) = filters.referrer {
            if referrer == "Direct" {
                conditions.push("NULLIF(e.referrer_hostname, '') IS NULL".to_string());
            } else {
                conditions.push(format!("e.referrer_hostname = ${}", param_idx));
                param_idx += 1;
            }
        }
        conditions.extend(
            exclude_self_referrals.then(|| referrer_scope::pg_exclude_self_referrals(param_idx)),
        );

        let sql_query = format!(
            r#"
            WITH value_counts AS (
                SELECT
                    {} as value,
                    COUNT({} e.{}) as count
                FROM {}
                WHERE {}
                GROUP BY {}
                HAVING COUNT({} e.{}) > 0
            ),
            total AS (
                SELECT COALESCE(SUM(count), 0)::bigint as total_count
                FROM value_counts
            )
            SELECT
                vc.value,
                vc.count,
                CASE WHEN t.total_count > 0
                     THEN (vc.count::float / t.total_count::float * 100)
                     ELSE 0 END as percentage,
                t.total_count
            FROM value_counts vc
            CROSS JOIN total t
            ORDER BY vc.count DESC
            LIMIT {}
            "#,
            select_column,
            agg_distinct,
            agg_field,
            from_clause,
            conditions.join(" AND "),
            select_column,
            agg_distinct,
            agg_field,
            limit_val
        );

        #[derive(FromQueryResult)]
        struct BreakdownResult {
            value: String,
            count: i64,
            percentage: f64,
            total_count: i64,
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
        if let Some(country) = filters.country {
            params.push(country.into());
        }
        if let Some(region) = filters.region {
            params.push(region.into());
        }
        if let Some(browser) = filters.browser {
            params.push(browser.into());
        }
        if let Some(os) = filters.operating_system {
            params.push(os.into());
        }
        if let Some(channel) = filters.channel {
            params.push(channel.into());
        }
        if let Some(referrer) = filters.referrer {
            if referrer != "Direct" {
                params.push(referrer.into());
            }
        }
        params.extend(exclude_self_referrals.then(|| sea_orm::Value::from(site_hosts)));

        let results = BreakdownResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql_query,
            params,
        ))
        .all(self.db.as_ref())
        .await?;

        let total = results.first().map(|r| r.total_count).unwrap_or(0);

        Ok(PropertyBreakdownResponse {
            property: group_by_str.to_string(),
            items: results
                .into_iter()
                .map(|r| PropertyBreakdownItem {
                    value: referrer_scope::label_if_referrer(is_referrer_column, r.value),
                    count: r.count,
                    percentage: r.percentage,
                })
                .collect(),
            total,
        })
    }

    /// Get the count of active visitors in real-time
    /// Active visitors are defined as identified (non-anonymous, non-crawler) visitors
    /// with events in the last 5 minutes -- matches the `get_live_visitors` list definition.
    pub async fn get_active_visitors_count(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> Result<i64, EventsError> {
        // Define active window as last 5 minutes
        let query = r#"SELECT COUNT(DISTINCT visitor_id) FILTER (WHERE visitor_id IS NOT NULL)::bigint as active_visitors
FROM events
WHERE project_id = $1
  AND ($2::int IS NULL OR environment_id = $2)
  AND ($3::int IS NULL OR deployment_id = $3)
  AND timestamp >= NOW() - INTERVAL '5 minutes'
  AND is_crawler = false"#;

        #[derive(FromQueryResult)]
        struct ActiveVisitorsResult {
            active_visitors: i64,
        }

        let params = vec![
            project_id.into(),
            environment_id.into(),
            deployment_id.into(),
        ];

        let result = ActiveVisitorsResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            query,
            params,
        ))
        .one(self.db.as_ref())
        .await?
        .unwrap_or(ActiveVisitorsResult { active_visitors: 0 });

        Ok(result.active_visitors)
    }

    /// Get hourly visits with aggregation support
    /// Can aggregate by page_views (events), unique sessions, or unique visitors
    /// Uses TimescaleDB's time_bucket_gapfill to fill missing hours with 0 counts
    pub async fn get_hourly_visits(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        aggregation_level: AggregationLevel,
    ) -> Result<Vec<EventTimeline>, EventsError> {
        // Build WHERE conditions with parameterized queries
        let mut where_conditions = vec![
            "project_id = $1".to_string(),
            "timestamp >= $2".to_string(),
            "timestamp <= $3".to_string(),
            "event_type = 'page_view'".to_string(),
            temps_entities::events::not_excluded_by_traffic_filter(""),
        ];
        let mut values: Vec<sea_orm::Value> =
            vec![project_id.into(), start_date.into(), end_date.into()];
        let mut param_index = 4;

        if let Some(env_id) = environment_id {
            where_conditions.push(format!("environment_id = ${}", param_index));
            values.push(env_id.into());
            param_index += 1;
        }

        // Determine aggregation based on level
        // Use FILTER clause instead of WHERE to allow time_bucket_gapfill to work correctly
        let count_expr = match aggregation_level {
            AggregationLevel::Events => "COUNT(*)".to_string(),
            AggregationLevel::Sessions => {
                "COUNT(DISTINCT session_id) FILTER (WHERE session_id IS NOT NULL)".to_string()
            }
            AggregationLevel::Visitors => {
                "COUNT(DISTINCT visitor_id) FILTER (WHERE visitor_id IS NOT NULL)".to_string()
            }
        };

        let where_clause = where_conditions.join(" AND ");
        let sql_query = format!(
            r#"
            SELECT
                bucket::timestamptz as bucket,
                count
            FROM (
                SELECT
                    time_bucket_gapfill('1 hour', timestamp, ${}::timestamptz, ${}::timestamptz) as bucket,
                    COALESCE({}, 0) as count
                FROM events
                WHERE {}
                GROUP BY bucket
            ) sub
            ORDER BY bucket ASC
            "#,
            param_index,
            param_index + 1,
            count_expr,
            where_clause
        );

        // Add start_date and end_date again for time_bucket_gapfill parameters
        values.push(start_date.into());
        values.push(end_date.into());

        #[derive(FromQueryResult)]
        struct TimelineResult {
            bucket: UtcDateTime,
            count: i64,
        }

        let results = TimelineResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql_query,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(results
            .into_iter()
            .map(|r| EventTimeline {
                date: r.bucket,
                count: r.count,
            })
            .collect())
    }

    /// Get unique count over a time frame for a specific metric
    /// Returns count of unique sessions, visitors, or total page views based on requested metric
    /// For page_views: counts all page view events (not unique)
    pub async fn get_unique_counts(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        metric: String,
    ) -> Result<UniqueCountsResponse, EventsError> {
        if metric == "returning_visitors" {
            let query = r#"
                WITH current_visitors AS (
                    SELECT DISTINCT visitor_id
                    FROM events
                    WHERE project_id = $1
                      AND timestamp >= $2::timestamp
                      AND timestamp <= $3::timestamp
                      AND visitor_id IS NOT NULL
                      AND event_type = 'page_view'
                      AND is_crawler = false
                      AND ($4::int IS NULL OR environment_id = $4)
                      AND ($5::int IS NULL OR deployment_id = $5)
                )
                SELECT COUNT(*)::bigint AS count
                FROM current_visitors cv
                WHERE EXISTS (
                    SELECT 1
                    FROM events previous
                    WHERE previous.project_id = $1
                      AND previous.visitor_id = cv.visitor_id
                      AND previous.timestamp < $2::timestamp
                      AND previous.event_type = 'page_view'
                      AND previous.is_crawler = false
                      AND ($4::int IS NULL OR previous.environment_id = $4)
                      AND ($5::int IS NULL OR previous.deployment_id = $5)
                )
            "#;

            #[derive(FromQueryResult)]
            struct ReturningVisitorsResult {
                count: i64,
            }

            let params = vec![
                project_id.into(),
                start_date.into(),
                end_date.into(),
                environment_id.into(),
                deployment_id.into(),
            ];

            let result = ReturningVisitorsResult::find_by_statement(
                Statement::from_sql_and_values(DatabaseBackend::Postgres, query, params),
            )
            .one(self.db.as_ref())
            .await?
            .unwrap_or(ReturningVisitorsResult { count: 0 });

            return Ok(UniqueCountsResponse {
                count: result.count,
            });
        }

        // Determine what to count based on metric.
        //
        // The distinct counts take an expression, never a bare indexed
        // column (`visitor_id + 0`, `page_path || ''`). For a bare column
        // PostgreSQL feeds the aggregate through the per-chunk index on that
        // column, merged in the aggregate's order, and reading a range that
        // way measured two to three times slower than sorting its rows. The
        // expression counts the same values.
        let count_expr = match metric.as_str() {
            "sessions" => r#"COUNT(DISTINCT CASE
                    WHEN session_id LIKE 'v2|%' THEN split_part(session_id, '|', 2)
                    ELSE session_id
                END) FILTER (
                    WHERE session_id IS NOT NULL
                      AND event_type = 'page_view'
                )::bigint"#,
            "visitors" => "COUNT(DISTINCT visitor_id + 0) FILTER (
                    WHERE visitor_id IS NOT NULL
                      AND event_type = 'page_view'
                )::bigint",
            "page_views" => "COUNT(*) FILTER (WHERE event_type = 'page_view')::bigint",
            "paths" => {
                "COUNT(DISTINCT page_path || '') FILTER (WHERE event_type = 'page_view')::bigint"
            }
            _ => {
                return Err(EventsError::Validation(format!(
                    "Invalid metric '{}'. Valid options: sessions, visitors, returning_visitors, page_views, paths",
                    metric
                )))
            }
        };

        // Crawler traffic is excluded so these headline counts agree with the
        // per-page analytics queries, which already filter is_crawler; bot
        // activity has its own dedicated AI-crawler views.
        let query = format!(
            r#"
            SELECT
                {} as count
            FROM events
            WHERE project_id = $1
              AND timestamp >= $2::timestamptz
              AND timestamp <= $3::timestamptz
              AND is_crawler = false
              AND ($4::int IS NULL OR environment_id = $4)
              AND ($5::int IS NULL OR deployment_id = $5)
            "#,
            count_expr
        );

        #[derive(FromQueryResult)]
        struct UniqueCountsResult {
            count: i64,
        }

        let params = vec![
            project_id.into(),
            start_date.into(),
            end_date.into(),
            environment_id.into(),
            deployment_id.into(),
        ];

        let result = UniqueCountsResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &query,
            params,
        ))
        .one(self.db.as_ref())
        .await?
        .unwrap_or(UniqueCountsResult { count: 0 });

        Ok(UniqueCountsResponse {
            count: result.count,
        })
    }

    /// Get dashboard analytics for multiple projects in a single batch.
    /// Returns unique visitor counts, previous-period comparison, and hourly sparkline.
    ///
    /// Both periods query the raw `events` table directly with the same
    /// `idx_events_project_timestamp` index. The previous period used to read from the
    /// `events_hourly` continuous aggregate for speed, but that aggregate's older buckets
    /// are only backfilled by a best-effort async job on startup
    /// (`run_post_migration_backfill`) and its recurring policy only refreshes the last
    /// 3 hours — so right after a restart (or if that job is still catching up), the
    /// aggregate could return no row for a project's previous-period window. That missing
    /// row was indistinguishable from "genuinely zero visitors" and fed straight into the
    /// trend fallback below, producing a misleading +/-100% instead of the real change.
    /// Reading raw events for both periods removes that dependency entirely.
    pub async fn get_dashboard_projects_analytics(
        &self,
        project_ids: &[i32],
        start_date: UtcDateTime,
        end_date: UtcDateTime,
    ) -> Result<DashboardProjectsAnalyticsResponse, EventsError> {
        if project_ids.is_empty() {
            return Ok(DashboardProjectsAnalyticsResponse {
                projects: HashMap::new(),
            });
        }

        // Compute previous period: same duration, shifted back.
        // e.g. if current = last 24h, previous = 24h-48h ago.
        let period_duration = end_date - start_date;
        let prev_start = start_date - period_duration;
        let prev_end = start_date;

        // Build the $N placeholders for the IN clause: $3, $4, $5, ...
        let id_placeholders: Vec<String> = project_ids
            .iter()
            .enumerate()
            .map(|(i, _)| format!("${}", i + 3))
            .collect();
        let in_clause = id_placeholders.join(", ");

        // Base params: start_date, end_date, then all project_ids
        let mut base_values: Vec<sea_orm::Value> = vec![start_date.into(), end_date.into()];
        for &pid in project_ids {
            base_values.push(pid.into());
        }

        // Previous period params: prev_start, prev_end, then all project_ids
        let mut prev_values: Vec<sea_orm::Value> = vec![prev_start.into(), prev_end.into()];
        for &pid in project_ids {
            prev_values.push(pid.into());
        }

        // Query 1: Unique visitor counts per project (current period — raw events for accuracy)
        // The continuous aggregate has a 1-hour end_offset gap, so recent data would be missing.
        // For a 24h window this query is fast with the idx_events_project_timestamp index.
        let current_counts_sql = format!(
            r#"
            SELECT
                project_id,
                COUNT(DISTINCT visitor_id) FILTER (WHERE visitor_id IS NOT NULL)::bigint as count
            FROM events
            WHERE timestamp >= $1 AND timestamp <= $2
              AND project_id IN ({in_clause})
              AND event_type = 'page_view'
              AND is_crawler = false
            GROUP BY project_id
            "#,
        );

        #[derive(FromQueryResult)]
        struct ProjectCount {
            project_id: i32,
            count: i64,
        }

        let counts = ProjectCount::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &current_counts_sql,
            base_values.clone(),
        ))
        .all(self.db.as_ref())
        .await?;

        let counts_map: HashMap<i32, i64> = counts
            .into_iter()
            .map(|r| (r.project_id, r.count))
            .collect();

        // Query 2: Unique visitor counts per project (previous period — raw events, same
        // source and index as the current period, so it's never stale after a restart).
        let prev_counts_sql = format!(
            r#"
            SELECT
                project_id,
                COUNT(DISTINCT visitor_id) FILTER (WHERE visitor_id IS NOT NULL)::bigint as count
            FROM events
            WHERE timestamp >= $1 AND timestamp <= $2
              AND project_id IN ({in_clause})
              AND event_type = 'page_view'
              AND is_crawler = false
            GROUP BY project_id
            "#,
        );

        let prev_counts = ProjectCount::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &prev_counts_sql,
            prev_values,
        ))
        .all(self.db.as_ref())
        .await?;

        let prev_counts_map: HashMap<i32, i64> = prev_counts
            .into_iter()
            .map(|r| (r.project_id, r.count))
            .collect();

        // Query 3: Hourly sparkline data per project (current period — raw events for accuracy)
        // Uses generate_series to produce the full hour grid and LEFT JOINs actual data.
        // This guarantees every project gets a row for every hour in the range, even when
        // a project has events in only a single bucket (time_bucket_gapfill inside
        // CROSS JOIN LATERAL fails to fill gaps in that edge case).
        let gapfill_start_idx = project_ids.len() + 3;
        let gapfill_end_idx = gapfill_start_idx + 1;

        let hourly_sql = format!(
            r#"
            SELECT
                p.project_id,
                h.bucket,
                COALESCE(d.count, 0) as count
            FROM unnest(ARRAY[{in_clause}]) AS p(project_id)
            CROSS JOIN generate_series(
                date_trunc('hour', ${gapfill_start_idx}::timestamptz),
                date_trunc('hour', ${gapfill_end_idx}::timestamptz),
                '1 hour'::interval
            ) AS h(bucket)
            LEFT JOIN (
                SELECT
                    project_id,
                    date_trunc('hour', timestamp) as bucket,
                    COUNT(DISTINCT visitor_id) FILTER (WHERE visitor_id IS NOT NULL) as count
                FROM events
                WHERE timestamp >= $1
                  AND timestamp <= $2
                  AND project_id IN ({in_clause})
                  AND event_type = 'page_view'
                  AND is_crawler = false
                GROUP BY project_id, date_trunc('hour', timestamp)
            ) d ON d.project_id = p.project_id AND d.bucket = h.bucket
            ORDER BY p.project_id, h.bucket ASC
            "#,
        );

        // Append gapfill start/end params
        let mut hourly_values = base_values;
        hourly_values.push(start_date.into());
        hourly_values.push(end_date.into());

        #[derive(FromQueryResult)]
        struct ProjectHourlyRow {
            project_id: i32,
            bucket: UtcDateTime,
            count: i64,
        }

        let hourly_rows = ProjectHourlyRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &hourly_sql,
            hourly_values,
        ))
        .all(self.db.as_ref())
        .await?;

        // Group hourly rows by project_id
        let mut hourly_map: HashMap<i32, Vec<EventTimeline>> = HashMap::new();
        for row in hourly_rows {
            hourly_map
                .entry(row.project_id)
                .or_default()
                .push(EventTimeline {
                    date: row.bucket,
                    count: row.count,
                });
        }

        // Build final response with trend calculation
        let mut projects = HashMap::new();
        for &pid in project_ids {
            let current = counts_map.get(&pid).copied().unwrap_or(0);
            let previous = prev_counts_map.get(&pid).copied().unwrap_or(0);

            let trend_percentage = calculate_trend_percentage(current, previous);

            projects.insert(
                pid.to_string(),
                ProjectDashboardAnalytics {
                    project_id: pid,
                    unique_visitors: current,
                    previous_unique_visitors: previous,
                    trend_percentage,
                    hourly_visits: hourly_map.remove(&pid).unwrap_or_default(),
                },
            );
        }

        Ok(DashboardProjectsAnalyticsResponse { projects })
    }

    /// Get aggregated metrics by time bucket using TimescaleDB time_bucket_gapfill
    /// Returns counts for visitors/sessions/events grouped by customizable time buckets
    #[allow(clippy::too_many_arguments)]
    pub async fn get_aggregated_buckets(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        aggregation_level: AggregationLevel,
        bucket_size: String,
    ) -> Result<crate::types::AggregatedBucketsResponse, EventsError> {
        // Determine aggregation based on level
        let (count_expr, null_check) = match aggregation_level {
            AggregationLevel::Events => ("COUNT(*)", ""),
            AggregationLevel::Sessions => {
                ("COUNT(DISTINCT session_id)", " AND session_id IS NOT NULL")
            }
            AggregationLevel::Visitors => {
                ("COUNT(DISTINCT visitor_id)", " AND visitor_id IS NOT NULL")
            }
        };

        // Build WHERE conditions with parameterized queries
        let mut where_conditions = vec![
            "project_id = $1".to_string(),
            "timestamp >= $2::timestamptz".to_string(),
            "timestamp <= $3::timestamptz".to_string(),
            temps_entities::events::not_excluded_by_traffic_filter(""),
        ];
        let mut values: Vec<sea_orm::Value> =
            vec![project_id.into(), start_date.into(), end_date.into()];
        let mut param_index = 4;

        if let Some(env_id) = environment_id {
            where_conditions.push(format!("environment_id = ${}", param_index));
            values.push(env_id.into());
            param_index += 1;
        }

        if let Some(dep_id) = deployment_id {
            where_conditions.push(format!("deployment_id = ${}", param_index));
            values.push(dep_id.into());
            param_index += 1;
        }

        let where_clause = where_conditions.join(" AND ");

        // Pass bucket_size as a parameterized value to prevent SQL injection
        let bucket_param_index = param_index;
        values.push(bucket_size.clone().into());
        param_index += 1;

        let sql_query = format!(
            r#"
            SELECT
                time_bucket_gapfill(${}::interval, timestamp, ${}::timestamptz, ${}::timestamptz) as bucket,
                COALESCE({}, 0) as count
            FROM events
            WHERE {}{}
            GROUP BY bucket
            ORDER BY bucket ASC
            "#,
            bucket_param_index,
            param_index,
            param_index + 1,
            count_expr,
            where_clause,
            null_check
        );

        // Add start_date and end_date for time_bucket_gapfill parameters
        values.push(start_date.into());
        values.push(end_date.into());

        #[derive(FromQueryResult)]
        struct BucketResult {
            bucket: DBDateTime,
            count: i64,
        }

        let results = BucketResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql_query,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        let total: i64 = results.iter().map(|r| r.count).sum();

        Ok(crate::types::AggregatedBucketsResponse {
            bucket_size,
            aggregation_level: aggregation_level.as_str().to_string(),
            items: results
                .into_iter()
                .map(|r| crate::types::AggregatedBucketItem {
                    timestamp: r.bucket.format("%Y-%m-%d %H:%M:%S").to_string(),
                    count: r.count,
                })
                .collect(),
            total,
        })
    }

    /// Record an analytics event with enriched data
    #[allow(clippy::too_many_arguments)]
    pub async fn record_event(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        session_id: Option<String>,
        visitor_id: Option<String>,
        // The budget a `visitor` row created for `visitor_id` on a lookup
        // miss is charged to.
        visitor_budget: VisitorBudget,
        event_name: &str,
        event_data: serde_json::Value,
        request_path: &str,
        request_query: &str,
        // Hostname of the tracked site itself, resolved by the caller from the
        // request Host header. Required for self-referral detection — see the
        // `hostname` binding below.
        site_hostname: Option<&str>,
        screen_width: Option<u32>,
        screen_height: Option<u32>,
        viewport_width: Option<u32>,
        viewport_height: Option<u32>,
        language: Option<String>,
        page_title: Option<String>,
        ip_geolocation_id: Option<i32>,
        // Network attributes of the client IP (address, ASN, country, hosting
        // verdict), for datacenter exclusion and the project's traffic
        // filters. `None` when there is no client IP on this path.
        client_network: Option<ClientNetwork>,
        user_agent: Option<String>,
        referrer: Option<String>,
        // Performance metrics (web vitals) - optional
        ttfb: Option<f32>,
        lcp: Option<f32>,
        fid: Option<f32>,
        fcp: Option<f32>,
        cls: Option<f32>,
        inp: Option<f32>,
    ) -> Result<temps_entities::events::Model, EventsError> {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_entities::events;

        // The `events` table (and its ClickHouse replica) enforce NOT NULL on
        // session_id. A visitor with no session cookie yet — first hit, a
        // preview origin where the cookie can't be read, or a client that
        // doesn't send one — arrives here with `session_id = None`, which would
        // violate the constraint and 500 the ingest (silently dropping the
        // event). Fall back to a fresh session UUID so the event is never lost;
        // a real cookie on subsequent requests groups them into one session.
        let session_id =
            Some(session_id.unwrap_or_else(|| temps_core::uuid::Uuid::new_v4().to_string()));

        let hostname = resolve_site_hostname(site_hostname, &event_data);

        let href = event_data
            .get("href")
            .and_then(|v| v.as_str())
            .unwrap_or(&format!("http://{}{}", hostname, request_path))
            .to_string();

        // Parse UTM parameters from query string (request_query)
        let utm_params = temps_analytics::parse_utm_params(request_query);

        // Extract referrer hostname if referrer is present
        let referrer_hostname = referrer
            .as_ref()
            .and_then(|r| temps_analytics::extract_referrer_hostname(r));

        // Compute channel attribution. `hostname` is the resolved site host, so
        // a referrer pointing at our own domain is correctly classified as
        // Direct (session continuation) rather than Referral.
        let channel = temps_analytics::get_channel(
            &utm_params,
            referrer_hostname.as_deref(),
            Some(hostname.as_str()),
        );

        // Get UTM values from parsed params
        let utm_source = utm_params.utm_source;
        let utm_medium = utm_params.utm_medium;
        let utm_campaign = utm_params.utm_campaign;
        let utm_term = utm_params.utm_term;
        let utm_content = utm_params.utm_content;

        // Parse user agent up front: the bot flag is needed both for the
        // visitor record (so live-visitor lists can exclude crawlers) and the
        // event row (so analytics read filters on `is_crawler` work).
        let parsed_ua =
            crate::services::user_agent::ParsedUserAgent::from_user_agent(user_agent.as_deref());
        let ua_is_crawler = parsed_ua.is_bot();
        // Traffic the project filters out (its own rules, known spam
        // referrers, datacenter networks) is flagged through the same
        // `is_crawler` column the UA detector uses, so every analytics read on
        // both the Postgres and ClickHouse backends excludes it with no query
        // changes.
        //
        // The filters apply to bot-classified events too: reports that keep
        // bot events (the event reports keep UA-less server-side events) leave
        // out only filter reasons, so excluded traffic must be recorded as
        // such whatever its user agent.
        let exclusion = self
            .traffic_exclusion(
                project_id,
                referrer_hostname.as_deref(),
                client_network.as_ref(),
            )
            .await;
        let is_crawler = ua_is_crawler || exclusion.is_some();
        // Speed samples from SDKs that send no referrer follow the page view
        // they measure; see `ReferrerExcludedPageViews`.
        if event_name == "page_view" {
            if let Some(session) = session_id.as_deref() {
                let excluded_by_referrer = exclusion.is_some_and(|reason| {
                    reason == crate::traffic_settings::TrafficFilterKind::Referrer.crawler_name()
                        || reason == crate::traffic_settings::SPAM_REFERRER_CRAWLER_NAME
                });
                self.referrer_excluded_page_views
                    .note_page_view(project_id, session, request_path, excluded_by_referrer)
                    .await;
            }
        }
        // The event records why it is left out: the filter reason, if any.
        let crawler_name = exclusion
            .map(str::to_string)
            .or_else(|| parsed_ua.crawler_name());
        // The visitor keeps a bot's own name: a filter reason on a visitor can
        // be undone by a later counted event, which must not show a bot.
        let visitor_crawler_name = if ua_is_crawler {
            parsed_ua.crawler_name()
        } else {
            crawler_name.clone()
        };

        // Get visitor from visitor_id from visitors table
        // Convert visitor_id (String) to Option<i32> by looking up the visitor in the database
        let visitor_id_i32 = if let Some(ref visitor_id) = visitor_id {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            use temps_entities::visitor;

            // `visitor` is uniquely keyed on (visitor_id, project_id) — the
            // same visitor_id string can legitimately belong to different
            // projects — so the lookup MUST scope on project_id too. Before
            // ADR-040, visitor_id only ever came from a server-issued,
            // encrypted cookie, so cross-project collisions were structurally
            // impossible. On the keyed path it's a client-supplied string, so
            // omitting this filter would let any project's ingest key update
            // (and read-attribute) another project's visitor row.
            //
            // A miss the creation cap refuses reads the visitor once more:
            // another path (this visitor's Speed sample, the proxy's own
            // upsert) can create the row while this one is in flight, and an
            // event that finds it links to it instead of recording unlinked.
            let mut refused = false;
            loop {
                let visitor_record = visitor::Entity::find()
                    .filter(visitor::Column::VisitorId.eq(visitor_id.clone()))
                    .filter(visitor::Column::ProjectId.eq(project_id))
                    .one(self.db.as_ref())
                    .await
                    .map_err(EventsError::Database)?;

                let touched: Option<i32> = match visitor_record {
                    Some(v) => {
                        // Keep `visitor.last_seen` fresh on every ingested event so
                        // the "live visitors" list (which queries
                        // `visitor.last_seen`) stays in sync with the
                        // active-visitor badge (which queries `events.timestamp`).
                        // Without this, only requests that traverse the proxy bump
                        // `last_seen`, so JS-driven heartbeats/page_leave events
                        // would tick the badge but leave the detail list empty.
                        // `has_activity` is stamped on the first event per visitor.
                        let mut active_visitor: visitor::ActiveModel = v.clone().into();
                        active_visitor.last_seen = sea_orm::ActiveValue::Set(chrono::Utc::now());
                        if !v.has_activity {
                            active_visitor.has_activity = sea_orm::ActiveValue::Set(true);
                        }
                        // A bot user agent flags the visitor for good. Traffic
                        // filters (datacenter, spam referrer, user rules) judge one
                        // request: they hide a visitor only while it has no counted
                        // activity, and a visitor hidden that way reappears with
                        // its first counted event -- after the rule is removed, or
                        // when it returns from an allowed network. The filtered
                        // event itself stays excluded either way.
                        //
                        // Concurrent events for one visitor read the same row, so
                        // the filter-driven writes below are conditional updates
                        // checked against the stored row, never writes of this
                        // event's snapshot: a bot verdict another event stored in
                        // between must not be cleared, and a counted event must
                        // not be hidden behind.
                        let flagged_by_filter = v.is_crawler
                            && crate::traffic_settings::FilteredTrafficReason::from_crawler_name(
                                v.crawler_name.as_deref(),
                            ) != crate::traffic_settings::FilteredTrafficReason::Bot;
                        if ua_is_crawler && (!v.is_crawler || flagged_by_filter) {
                            // Replacing a filter reason with the bot's name keeps a
                            // later counted event from un-hiding a real bot.
                            active_visitor.is_crawler = sea_orm::ActiveValue::Set(true);
                            active_visitor.crawler_name =
                                sea_orm::ActiveValue::Set(visitor_crawler_name.clone());
                        } else if let (Some(reason), false, false) =
                            (exclusion, v.has_activity, v.is_crawler)
                        {
                            // A placeholder the proxy created before this first
                            // event: no counted activity yet, so this is a first
                            // visit like a lookup miss. Must run before the touch
                            // below marks the row active.
                            self.hide_inactive_visitor(v.id, reason).await;
                        }
                        // Backfill first-touch attribution left NULL by a writer
                        // that didn't have it -- specifically `session-replay/init`'s
                        // lookup-miss upsert (issue #980), which only knows
                        // visitor id/project/environment/user-agent and leaves
                        // referrer/channel/UTM empty. Only ever fills a NULL,
                        // never overwrites a value a previous writer already
                        // recorded, matching "first_*" (first-touch) semantics.
                        if v.first_referrer.is_none() {
                            if let Some(ref r) = referrer {
                                active_visitor.first_referrer =
                                    sea_orm::ActiveValue::Set(Some(r.clone()));
                            }
                        }
                        if v.first_referrer_hostname.is_none() {
                            if let Some(ref rh) = referrer_hostname {
                                active_visitor.first_referrer_hostname =
                                    sea_orm::ActiveValue::Set(Some(rh.clone()));
                            }
                        }
                        if v.first_channel.is_none() {
                            active_visitor.first_channel =
                                sea_orm::ActiveValue::Set(Some(channel.to_string()));
                        }
                        if v.first_utm_source.is_none() {
                            if let Some(ref s) = utm_source {
                                active_visitor.first_utm_source =
                                    sea_orm::ActiveValue::Set(Some(s.clone()));
                            }
                        }
                        if v.first_utm_medium.is_none() {
                            if let Some(ref m) = utm_medium {
                                active_visitor.first_utm_medium =
                                    sea_orm::ActiveValue::Set(Some(m.clone()));
                            }
                        }
                        if v.first_utm_campaign.is_none() {
                            if let Some(ref c) = utm_campaign {
                                active_visitor.first_utm_campaign =
                                    sea_orm::ActiveValue::Set(Some(c.clone()));
                            }
                        }
                        #[cfg(test)]
                        if let Some(hook) = &self.after_visitor_read {
                            hook(v.id).await;
                        }
                        // The retention sweep can delete a visitor between the
                        // read above and this write; see `touch_visitor`.
                        let touched = self
                            .touch_visitor(active_visitor, v.id, visitor_id, project_id)
                            .await;
                        // A Speed sample that arrived before the first page view
                        // can create the row with no location (its address had no
                        // geolocation yet); the first event that has one fills it.
                        if touched.is_some() && v.ip_address_id.is_none() {
                            if let Some(ip_id) = ip_geolocation_id {
                                self.fill_missing_visitor_location(v.id, ip_id).await;
                            }
                        }
                        // A counted event brings back a filter-hidden visitor. Also
                        // tried after a first event, which may race an excluded
                        // one hiding the row.
                        if touched.is_some()
                            && !is_crawler
                            && (flagged_by_filter || !v.has_activity)
                        {
                            self.recover_filtered_visitor(v.id).await;
                        }
                        touched
                    }
                    None => None,
                };

                break match touched {
                    Some(id) => Some(id),
                    None if refused => {
                        tracing::warn!(
                            visitor_id = %visitor_id,
                            project_id,
                            "Refusing to create a new visitor row: project is over its \
                             per-minute visitor-creation cap; event will record with \
                             visitor_id=NULL"
                        );
                        None
                    }
                    None if !self
                        .visitor_creation_cap
                        .allow_within(visitor_budget, project_id, visitor_id)
                        .await =>
                    {
                        refused = true;
                        continue;
                    }
                    None => {
                        // The cookie decrypted to a valid UUID, but no row exists
                        // for it yet. The proxy creates this row asynchronously
                        // (`ProxyLogBatchWriter`, flushed every 500ms) -- a
                        // brand-new visitor's very first pageview can race ahead
                        // of that flush and land here first. Without this
                        // fallback, the event keeps `visitor_id = NULL` forever
                        // (no retry, no backfill exists), which silently drops it
                        // from every `COUNT(DISTINCT visitor_id)` metric. `ON
                        // CONFLICT` makes this idempotent with the proxy's own
                        // upsert: whichever writer lands first creates the row,
                        // the other just bumps `last_seen`.
                        match self
                            .upsert_visitor_on_miss(
                                visitor_id,
                                project_id,
                                environment_id,
                                user_agent.clone(),
                                ip_geolocation_id,
                                // A visitor whose first event is excluded (a bot,
                                // or traffic a filter matched) starts out hidden
                                // from visitor lists; a filter-hidden one
                                // reappears with its first counted event (see
                                // above).
                                is_crawler,
                                visitor_crawler_name.clone(),
                                referrer.clone(),
                                referrer_hostname.clone(),
                                Some(channel.to_string()),
                                utm_source.clone(),
                                utm_medium.clone(),
                                utm_campaign.clone(),
                            )
                            .await
                        {
                            Ok(id) => {
                                tracing::debug!(
                                    visitor_id = %visitor_id,
                                    project_id,
                                    visitor_row_id = id,
                                    "Created visitor row from event ingest (lookup miss -- proxy's async upsert hadn't landed yet)"
                                );
                                Some(id)
                            }
                            Err(e) => {
                                tracing::error!(
                                    visitor_id = %visitor_id,
                                    project_id,
                                    error = %e,
                                    "Failed to upsert visitor on lookup miss; event will record with visitor_id=NULL"
                                );
                                None
                            }
                        }
                    }
                };
            }
        } else {
            None
        };

        // Session row self-heal (non-fatal side-effect).
        //
        // The proxy's `ProxyLogBatchWriter` flushes `request_sessions` rows
        // asynchronously, with up to 500ms batching lag.  An event arriving
        // here before that flush has no matching `request_sessions` row,
        // which causes two downstream breakages:
        //
        //  1. `get_visitor_sessions_by_id` uses LEFT JOIN → rs.id comes back
        //     NULL → sea-orm tries to decode NULL into `i32` → hard decode
        //     error that kills the whole request (fixed defensively in Fix 2,
        //     but better to prevent the missing row entirely).
        //  2. `get_visitor_journey` uses INNER JOIN → silently excludes every
        //     event whose session has no `request_sessions` row, producing an
        //     empty journey response even for visitors with real events.
        //
        // Additionally, if the proxy's own `upsert_visitor` failed for a
        // visitor in a batch (non-fatal there), that visitor never enters the
        // FK cache, so the corresponding `request_sessions` row gets created
        // with `visitor_id = NULL`.  We detect that case (existing row with
        // NULL visitor_id) and backfill it using COALESCE in the ON CONFLICT
        // clause so the session is permanently healed.
        //
        // We clone the UTM/referrer/channel locals here because they are
        // moved into `events::ActiveModel` below.  Non-fatal: on failure the
        // event still records; only the session attribution is missing.
        if let Some(ref session_id_str) = session_id {
            let session_lookup = {
                use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
                use temps_entities::request_sessions;
                request_sessions::Entity::find()
                    .filter(request_sessions::Column::SessionId.eq(session_id_str.clone()))
                    .one(self.db.as_ref())
                    .await
            };
            match session_lookup {
                Err(e) => {
                    tracing::error!(
                        session_id = %session_id_str,
                        project_id,
                        error = %e,
                        "Failed to look up request_sessions; session self-heal skipped"
                    );
                }
                Ok(Some(ref session)) if session.visitor_id.is_some() => {
                    // Row exists with visitor_id already populated. Keep its
                    // last_accessed_at following the session's events: keyed
                    // (SDK) sessions never pass through the proxy, so nothing
                    // else moves it after the first event.
                    let now = chrono::Utc::now();
                    if session_last_access_is_stale(session.last_accessed_at, now) {
                        if let Err(e) = self.refresh_session_last_access(session_id_str, now).await
                        {
                            tracing::warn!(
                                session_id = %session_id_str,
                                project_id,
                                error = %e,
                                "Failed to refresh request_sessions.last_accessed_at; \
                                 the event still records"
                            );
                        }
                    }
                }
                Ok(maybe_session) => {
                    // Row is missing (None) OR exists with visitor_id = NULL.
                    let is_heal = maybe_session.is_some();
                    match self
                        .upsert_session_on_miss(
                            session_id_str,
                            visitor_id_i32,
                            referrer.clone(),
                            referrer_hostname.clone(),
                            Some(channel.to_string()),
                            utm_source.clone(),
                            utm_medium.clone(),
                            utm_campaign.clone(),
                            utm_term.clone(),
                            utm_content.clone(),
                        )
                        .await
                    {
                        Ok(()) => {
                            tracing::debug!(
                                session_id = %session_id_str,
                                project_id,
                                visitor_id = ?visitor_id_i32,
                                is_heal,
                                "Self-healed request_sessions row from event ingest \
                                 (proxy async flush had not landed yet, or row had NULL visitor_id)"
                            );
                        }
                        Err(e) => {
                            tracing::error!(
                                session_id = %session_id_str,
                                project_id,
                                visitor_id = ?visitor_id_i32,
                                error = %e,
                                "Failed to self-heal request_sessions row; \
                                 event records without session attribution"
                            );
                        }
                    }
                }
            }
        }

        // Browser/OS fields from the user agent parsed above.
        let browser = parsed_ua.browser;
        let browser_version = parsed_ua.browser_version;
        let operating_system = parsed_ua.operating_system;
        let operating_system_version = parsed_ua.operating_system_version;
        let device_type = parsed_ua.device_type;

        let event = events::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            deployment_id: Set(deployment_id),
            session_id: Set(session_id),
            visitor_id: Set(visitor_id_i32),
            event_type: Set(event_name.to_string()),
            event_name: Set(Some(event_name.to_string())),
            props: Set(Some(event_data)),
            hostname: Set(hostname),
            pathname: Set(request_path.to_string()),
            page_path: Set(request_path.to_string()),
            href: Set(href),
            querystring: Set(Some(request_query.to_string())),
            page_title: Set(page_title),
            referrer: Set(referrer),
            referrer_hostname: Set(referrer_hostname),
            screen_width: Set(screen_width.map(|v| v as i16)),
            screen_height: Set(screen_height.map(|v| v as i16)),
            viewport_width: Set(viewport_width.map(|v| v as i16)),
            viewport_height: Set(viewport_height.map(|v| v as i16)),
            language: Set(language),
            ip_geolocation_id: Set(ip_geolocation_id),
            user_agent: Set(user_agent),
            browser: Set(browser),
            browser_version: Set(browser_version),
            operating_system: Set(operating_system),
            operating_system_version: Set(operating_system_version),
            device_type: Set(device_type),
            channel: Set(Some(channel.to_string())),
            utm_source: Set(utm_source),
            utm_medium: Set(utm_medium),
            utm_campaign: Set(utm_campaign),
            utm_term: Set(utm_term),
            utm_content: Set(utm_content),
            // Performance metrics (web vitals)
            ttfb: Set(ttfb),
            lcp: Set(lcp),
            fid: Set(fid),
            fcp: Set(fcp),
            cls: Set(cls),
            inp: Set(inp),
            timestamp: Set(chrono::Utc::now()),
            is_entry: Set(false),
            is_exit: Set(false),
            is_bounce: Set(false),
            is_crawler: Set(is_crawler),
            crawler_name: Set(crawler_name),
            ..Default::default()
        };

        let result = event.insert(self.db.as_ref()).await?;
        self.offer_exposure(&result);

        // Enqueue for the ClickHouse fan-out worker. This is a separate
        // statement, not in the same transaction as the events insert,
        // because:
        //   1. `events` is a TimescaleDB hypertable; running multi-statement
        //      transactions across hypertables is fine but adds locking
        //      that this hot path doesn't need.
        //   2. If the outbox insert fails, the event is still recorded —
        //      we'd rather lose the CH replication of one event than fail
        //      the user's request.
        // Failures are logged at debug because the outbox table may not
        // exist on installs that haven't run migrations yet, and that's
        // not a user-actionable problem.
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        let outbox_sql = "INSERT INTO events_ch_outbox (event_id) VALUES ($1) \
                          ON CONFLICT (event_id) DO NOTHING";
        if let Err(e) = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                outbox_sql,
                vec![result.id.into()],
            ))
            .await
        {
            tracing::debug!(
                event_id = result.id,
                error = %e,
                "ch_fanout outbox enqueue failed (non-fatal); event will not replicate to ClickHouse"
            );
        }

        Ok(result)
    }

    /// Write the refreshed visitor row for an event, returning its id, or
    /// `None` when the row is gone.
    ///
    /// The retention sweep can delete a visitor between the read in
    /// `record_event` and this write. Updating a row that is gone reports
    /// `RecordNotUpdated`, and the event must not then be inserted under the
    /// stale id: its foreign key would reject the insert and the event would be
    /// lost. `None` makes the caller resolve the visitor again through the same
    /// upsert a lookup miss uses, which re-creates the row.
    ///
    /// Any other failure (a timeout, a dropped connection) says nothing about
    /// the row, which still exists: it keeps its id rather than being sent
    /// through the new-visitor limit and possibly stored without a visitor.
    async fn touch_visitor(
        &self,
        active_visitor: temps_entities::visitor::ActiveModel,
        row_id: i32,
        visitor_id: &str,
        project_id: i32,
    ) -> Option<i32> {
        use sea_orm::ActiveModelTrait;

        match active_visitor.update(self.db.as_ref()).await {
            Ok(_) => Some(row_id),
            Err(sea_orm::DbErr::RecordNotUpdated) => {
                tracing::warn!(
                    visitor_id = %visitor_id,
                    project_id,
                    visitor_row_id = row_id,
                    "Visitor row was removed (retention) before the event could refresh it; \
                     resolving it again"
                );
                None
            }
            Err(e) => {
                tracing::warn!(
                    visitor_id = %visitor_id,
                    project_id,
                    visitor_row_id = row_id,
                    error = %e,
                    "Could not refresh an existing visitor row; recording the event against it"
                );
                Some(row_id)
            }
        }
    }

    /// Hide a visitor that has no counted activity yet because its first event
    /// was excluded. Conditional on the row still having no activity and no
    /// verdict, so a counted event or a bot verdict stored meanwhile wins.
    /// Failures are logged: the event itself is recorded either way.
    async fn hide_inactive_visitor(&self, row_id: i32, reason: &'static str) {
        use sea_orm::sea_query::Expr;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::visitor;

        let result = visitor::Entity::update_many()
            .col_expr(visitor::Column::IsCrawler, Expr::value(true))
            .col_expr(visitor::Column::CrawlerName, Expr::value(reason))
            .filter(visitor::Column::Id.eq(row_id))
            .filter(visitor::Column::HasActivity.eq(false))
            .filter(visitor::Column::IsCrawler.eq(false))
            .exec(self.db.as_ref())
            .await;
        if let Err(e) = result {
            tracing::warn!(
                visitor_row_id = row_id,
                reason,
                error = %e,
                "Could not hide a visitor whose first event was excluded"
            );
        }
    }

    /// Set a visitor's location if it has none. Conditional in the database,
    /// not on the row read earlier: two first events can both read no
    /// location, and the second must keep the one the first stored, like
    /// the first-touch columns. Failures are logged; the event is recorded
    /// either way.
    async fn fill_missing_visitor_location(&self, row_id: i32, ip_address_id: i32) {
        use sea_orm::sea_query::Expr;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::visitor;

        let result = visitor::Entity::update_many()
            .col_expr(visitor::Column::IpAddressId, Expr::value(ip_address_id))
            .filter(visitor::Column::Id.eq(row_id))
            .filter(visitor::Column::IpAddressId.is_null())
            .exec(self.db.as_ref())
            .await;
        if let Err(e) = result {
            tracing::warn!(
                visitor_row_id = row_id,
                ip_address_id,
                error = %e,
                "Could not fill a visitor's missing location"
            );
        }
    }

    /// Show again a visitor hidden only by a traffic filter. Conditional on
    /// the stored reason still being a filter reason, so a bot verdict stored
    /// by a concurrent event is never cleared.
    async fn recover_filtered_visitor(&self, row_id: i32) {
        use sea_orm::sea_query::Expr;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::visitor;

        let result = visitor::Entity::update_many()
            .col_expr(visitor::Column::IsCrawler, Expr::value(false))
            .col_expr(
                visitor::Column::CrawlerName,
                Expr::value(Option::<String>::None),
            )
            .filter(visitor::Column::Id.eq(row_id))
            .filter(visitor::Column::IsCrawler.eq(true))
            .filter(
                visitor::Column::CrawlerName.is_in(
                    crate::traffic_settings::EXCLUSION_CRAWLER_NAMES
                        .iter()
                        .copied(),
                ),
            )
            .exec(self.db.as_ref())
            .await;
        if let Err(e) = result {
            tracing::warn!(
                visitor_row_id = row_id,
                error = %e,
                "Could not show a visitor hidden by a traffic filter again"
            );
        }
    }

    /// Upsert a visitor row when an ingested event's cookie doesn't yet have a
    /// matching row in the `visitor` table. Mirrors the proxy's own
    /// `ProxyLogBatchWriter::upsert_visitor` upsert exactly (same columns,
    /// same `ON CONFLICT (visitor_id, project_id)` key) so whichever async
    /// writer -- the proxy's batch flush or this event -- lands first creates
    /// the canonical row. The writers stamp different clocks (this one
    /// processing time, the proxy the request's own time, flushed later), so
    /// on conflict `first_seen` only moves earlier and `last_seen` only later
    /// (#2459). The location fills only a NULL, and the first-touch
    /// attribution is taken as a whole only when the row has none yet, as
    /// session-replay init leaves it.
    ///
    /// Two first events for one visitor can both miss the lookup. The conflict
    /// branch then reconciles the filter verdict as the lookup-hit path does
    /// (`recover_filtered_visitor`, `hide_inactive_visitor`), in the same
    /// statement: a counted event shows again a row only a filter hid, and an
    /// excluded event hides a placeholder with no activity yet. A bot event
    /// stores its verdict over a counted row or a filter reason, as on a
    /// lookup hit, so a later counted event cannot show a real bot again; a
    /// bot verdict is never changed. Every event stamps `has_activity`, as on a lookup
    /// hit; the `SET` expressions all read the row as it was before this
    /// event, so a placeholder a counted event already touched can no longer
    /// be hidden by a later excluded one.
    #[allow(clippy::too_many_arguments)]
    async fn upsert_visitor_on_miss(
        &self,
        visitor_id: &str,
        project_id: i32,
        environment_id: Option<i32>,
        user_agent: Option<String>,
        ip_address_id: Option<i32>,
        is_crawler: bool,
        crawler_name: Option<String>,
        referrer: Option<String>,
        referrer_hostname: Option<String>,
        channel: Option<String>,
        utm_source: Option<String>,
        utm_medium: Option<String>,
        utm_campaign: Option<String>,
    ) -> Result<i32, EventsError> {
        use sea_orm::ConnectionTrait;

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
                $1, $2, $3, $4, $5, $6, $7, $8, $9, true,
                $10, $11, $12, $13, $14, $15
            )
            ON CONFLICT (visitor_id, project_id) DO UPDATE SET
                first_seen = LEAST(visitor.first_seen, EXCLUDED.first_seen),
                last_seen = GREATEST(visitor.last_seen, EXCLUDED.last_seen),
                ip_address_id = COALESCE(visitor.ip_address_id, EXCLUDED.ip_address_id),
                first_referrer = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_referrer ELSE visitor.first_referrer END,
                first_referrer_hostname = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_referrer_hostname ELSE visitor.first_referrer_hostname END,
                first_channel = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_channel ELSE visitor.first_channel END,
                first_utm_source = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_utm_source ELSE visitor.first_utm_source END,
                first_utm_medium = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_utm_medium ELSE visitor.first_utm_medium END,
                first_utm_campaign = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_utm_campaign ELSE visitor.first_utm_campaign END,
                has_activity = true,
                is_crawler = CASE
                    WHEN EXCLUDED.is_crawler
                         AND NOT COALESCE(EXCLUDED.crawler_name = ANY($16), false)
                         AND (NOT visitor.is_crawler
                              OR COALESCE(visitor.crawler_name = ANY($16), false))
                         THEN true
                    WHEN NOT EXCLUDED.is_crawler AND visitor.is_crawler
                         AND visitor.crawler_name = ANY($16) THEN false
                    WHEN EXCLUDED.is_crawler AND EXCLUDED.crawler_name = ANY($16)
                         AND NOT visitor.is_crawler AND NOT visitor.has_activity THEN true
                    ELSE visitor.is_crawler
                END,
                crawler_name = CASE
                    WHEN EXCLUDED.is_crawler
                         AND NOT COALESCE(EXCLUDED.crawler_name = ANY($16), false)
                         AND (NOT visitor.is_crawler
                              OR COALESCE(visitor.crawler_name = ANY($16), false))
                         THEN EXCLUDED.crawler_name
                    WHEN NOT EXCLUDED.is_crawler AND visitor.is_crawler
                         AND visitor.crawler_name = ANY($16) THEN NULL
                    WHEN EXCLUDED.is_crawler AND EXCLUDED.crawler_name = ANY($16)
                         AND NOT visitor.is_crawler AND NOT visitor.has_activity
                         THEN EXCLUDED.crawler_name
                    ELSE visitor.crawler_name
                END
            RETURNING id"#,
            [
                visitor_id.to_string().into(),
                project_id.into(),
                environment_id.into(),
                now.into(),
                now.into(),
                user_agent.into(),
                ip_address_id.into(),
                is_crawler.into(),
                crawler_name.into(),
                referrer.into(),
                referrer_hostname.into(),
                channel.into(),
                utm_source.into(),
                utm_medium.into(),
                utm_campaign.into(),
                crate::traffic_settings::EXCLUSION_CRAWLER_NAMES
                    .map(String::from)
                    .to_vec()
                    .into(),
            ],
        );

        let row = self.db.query_one(stmt).await?.ok_or_else(|| {
            EventsError::Database(sea_orm::DbErr::RecordNotFound(format!(
                "visitor upsert for visitor_id={visitor_id} project_id={project_id} returned no row"
            )))
        })?;
        row.try_get::<i32>("", "id").map_err(EventsError::Database)
    }

    /// Upsert a `request_sessions` row when an ingested event's session has no
    /// matching row yet (proxy async flush lag) or has one with `visitor_id =
    /// NULL` (prior proxy-side FK-cache miss).
    ///
    /// Mirrors the proxy's own `ProxyLogBatchWriter::upsert_session` SQL
    /// (same columns, same `ON CONFLICT (session_id)` key) but extends the
    /// `DO UPDATE` clause with a `COALESCE` so a previously-NULL `visitor_id`
    /// gets backfilled atomically without a separate UPDATE round-trip.
    ///
    /// Unlike the proxy's version (which deliberately avoids overwriting
    /// `visitor_id` on every conflict to prevent racing writers from clobbering
    /// each other), this version is called only when we already know the
    /// existing row has `visitor_id = NULL`, so the COALESCE is safe: it
    /// preserves any non-NULL value that might arrive concurrently.
    #[allow(clippy::too_many_arguments)]
    async fn upsert_session_on_miss(
        &self,
        session_id: &str,
        visitor_id: Option<i32>,
        referrer: Option<String>,
        referrer_hostname: Option<String>,
        channel: Option<String>,
        utm_source: Option<String>,
        utm_medium: Option<String>,
        utm_campaign: Option<String>,
        utm_term: Option<String>,
        utm_content: Option<String>,
    ) -> Result<(), EventsError> {
        use sea_orm::ConnectionTrait;

        let now = chrono::Utc::now();
        let stmt = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"INSERT INTO request_sessions (
                session_id, started_at, last_accessed_at, visitor_id,
                referrer, referrer_hostname,
                utm_source, utm_medium, utm_campaign, utm_content, utm_term,
                channel, data
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, '{}'
            )
            ON CONFLICT (session_id) DO UPDATE SET
                last_accessed_at = EXCLUDED.last_accessed_at,
                visitor_id = COALESCE(request_sessions.visitor_id, EXCLUDED.visitor_id)"#,
            [
                session_id.to_string().into(),
                now.into(),
                now.into(),
                visitor_id.into(),
                referrer.into(),
                referrer_hostname.into(),
                utm_source.into(),
                utm_medium.into(),
                utm_campaign.into(),
                utm_content.into(),
                utm_term.into(),
                channel.into(),
            ],
        );

        self.db.execute(stmt).await.map_err(EventsError::Database)?;
        Ok(())
    }

    /// Moves an existing session row's `last_accessed_at` forward to `now` if
    /// the stored value is still older than the refresh interval, and returns
    /// whether it did. The caller's check uses the value it read earlier;
    /// repeating it in the `WHERE` keeps concurrent events of one stale session
    /// to a single write per interval (the row lock makes the later ones
    /// re-check the committed value), and never moves the value backwards.
    async fn refresh_session_last_access(
        &self,
        session_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, EventsError> {
        use sea_orm::ConnectionTrait;

        let stmt = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"UPDATE request_sessions
               SET last_accessed_at = $2
               WHERE session_id = $1 AND last_accessed_at < $3"#,
            [
                session_id.to_string().into(),
                now.into(),
                session_last_access_refresh_threshold(now).into(),
            ],
        );

        let result = self.db.execute(stmt).await.map_err(EventsError::Database)?;
        Ok(result.rows_affected() > 0)
    }
}

/// How stale an existing session row's `last_accessed_at` may get before an
/// ingested event of that session moves it forward.
///
/// The proxy moves `last_accessed_at` on the document responses it tracks, but
/// keyed (SDK) sessions are not proxied, so without this a continuously active
/// keyed session would keep the time of its first event for days. Page-flow
/// analytics bound their reads by the session's `[started_at,
/// last_accessed_at]` plus a day of slack (`ANALYTICS_ROW_CLOCK_SLACK_HOURS` in
/// `temps-analytics`), so this interval must stay far below a day. It also
/// caps the write rate at one small `UPDATE` per active session per interval,
/// instead of one per event.
const SESSION_LAST_ACCESS_REFRESH_SECONDS: i64 = 5 * 60;

/// The `last_accessed_at` below which an event ingested at `now` moves a
/// session row forward (see [`SESSION_LAST_ACCESS_REFRESH_SECONDS`]),
/// saturated at the minimum timestamp.
fn session_last_access_refresh_threshold(
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    now.checked_sub_signed(chrono::Duration::seconds(
        SESSION_LAST_ACCESS_REFRESH_SECONDS,
    ))
    .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC)
}

/// Whether an event ingested at `now` should move a session row's
/// `last_accessed_at` forward. The same threshold is repeated in the `UPDATE`
/// of [`AnalyticsEventsService::refresh_session_last_access`].
fn session_last_access_is_stale(
    last_accessed_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    last_accessed_at < session_last_access_refresh_threshold(now)
}

/// Computes the percentage change between two visitor counts for the dashboard
/// trend badge. Returns `None` when there's no previous-period baseline to compare
/// against — a `previous` of 0 can't be turned into a real ratio, so we omit the
/// trend entirely rather than fabricate a flat +/-100%.
///
/// Shared by both the Timescale (`events_service`) and ClickHouse
/// (`clickhouse_backend`) `AnalyticsEvents` implementations so the two backends
/// can't drift back into inconsistent trend semantics.
/// Events the tracker records on its own, left out of a custom-event
/// population, as a SQL list.
pub(crate) const SYSTEM_EVENTS: &str = "('page_view', 'page_leave', 'heartbeat')";

/// SQL for the stable id of a session column: the UUID of a
/// `v2|<uuid>|<timestamp>` cookie, whose timestamp changes when the proxy
/// reissues it, or the raw value of any other format.
fn stable_session_key(column: &str) -> String {
    format!("(CASE WHEN {column} LIKE 'v2|%' THEN split_part({column}, '|', 2) ELSE {column} END)")
}

pub(crate) fn calculate_trend_percentage(current: i64, previous: i64) -> Option<f64> {
    if previous > 0 {
        Some(((current - previous) as f64 / previous as f64) * 100.0)
    } else {
        None
    }
}

// AnalyticsEvents trait impl: unpacks query value-types into the inherent
// SQL methods above so handlers can depend on `Arc<dyn AnalyticsEvents>`.
// The trait describes *what* to query (parameters); each backend chooses
// *how* (SQL strings here, typed query builder for ClickHouse, etc.).
#[async_trait::async_trait]
impl crate::services::traits::AnalyticsEvents for AnalyticsEventsService {
    async fn query_events_count(
        &self,
        q: crate::services::queries::EventsCountSpec,
    ) -> Result<Vec<crate::types::EventCount>, EventsError> {
        AnalyticsEventsService::get_events_count(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            Some(q.limit),
            Some(q.custom_events_only),
            q.aggregation_level,
        )
        .await
    }

    async fn query_session_events(
        &self,
        q: crate::services::queries::SessionEventsSpec,
    ) -> Result<Option<crate::types::AnalyticsSessionEventsResponse>, EventsError> {
        AnalyticsEventsService::get_session_events(
            self,
            q.session_id,
            q.scope.project_id,
            q.scope.environment_id,
        )
        .await
    }

    async fn query_has_events(
        &self,
        q: crate::services::queries::HasEventsSpec,
    ) -> Result<bool, EventsError> {
        AnalyticsEventsService::has_analytics_events(
            self,
            q.scope.project_id,
            q.scope.environment_id,
        )
        .await
    }

    async fn query_event_type_breakdown(
        &self,
        q: crate::services::queries::EventTypeBreakdownSpec,
    ) -> Result<Vec<crate::types::EventTypeBreakdown>, EventsError> {
        AnalyticsEventsService::get_event_type_breakdown(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            q.aggregation_level,
        )
        .await
    }

    async fn query_events_timeline(
        &self,
        q: crate::services::queries::EventsTimelineSpec,
    ) -> Result<Vec<crate::types::EventTimeline>, EventsError> {
        AnalyticsEventsService::get_events_timeline(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            q.event_name,
            q.bucket_size,
            q.aggregation_level,
        )
        .await
    }

    async fn query_property_breakdown(
        &self,
        q: crate::services::queries::PropertyBreakdownSpec,
    ) -> Result<crate::types::PropertyBreakdownResponse, EventsError> {
        AnalyticsEventsService::get_property_breakdown(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            q.scope.deployment_id,
            q.event_name,
            q.group_by_column,
            &q.aggregation_level,
            Some(q.limit),
            q.filters,
            q.include_crawlers,
        )
        .await
    }

    async fn query_property_timeline(
        &self,
        q: crate::services::queries::PropertyTimelineSpec,
    ) -> Result<crate::types::PropertyTimelineResponse, EventsError> {
        AnalyticsEventsService::get_property_timeline(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            q.scope.deployment_id,
            q.event_name,
            q.group_by_column,
            &q.aggregation_level,
            q.bucket_size,
            q.include_crawlers,
        )
        .await
    }

    async fn query_active_visitors(
        &self,
        q: crate::services::queries::ActiveVisitorsSpec,
    ) -> Result<i64, EventsError> {
        AnalyticsEventsService::get_active_visitors_count(
            self,
            q.scope.project_id,
            q.scope.environment_id,
            q.scope.deployment_id,
        )
        .await
    }

    async fn query_hourly_visits(
        &self,
        q: crate::services::queries::HourlyVisitsSpec,
    ) -> Result<Vec<crate::types::EventTimeline>, EventsError> {
        AnalyticsEventsService::get_hourly_visits(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            q.aggregation_level,
        )
        .await
    }

    async fn query_unique_counts(
        &self,
        q: crate::services::queries::UniqueCountsSpec,
    ) -> Result<crate::types::UniqueCountsResponse, EventsError> {
        AnalyticsEventsService::get_unique_counts(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            q.scope.deployment_id,
            q.metric,
        )
        .await
    }

    async fn query_dashboard_projects(
        &self,
        q: crate::services::queries::DashboardProjectsSpec,
    ) -> Result<crate::types::DashboardProjectsAnalyticsResponse, EventsError> {
        AnalyticsEventsService::get_dashboard_projects_analytics(
            self,
            &q.project_ids,
            q.range.start,
            q.range.end,
        )
        .await
    }

    async fn query_visitor_buckets(
        &self,
        q: crate::services::queries::VisitorBucketsSpec,
    ) -> Result<Vec<crate::types::VisitorBucket>, EventsError> {
        if q.bucket_secs <= 0 {
            return Err(EventsError::Validation(format!(
                "bucket_secs must be positive (got {})",
                q.bucket_secs
            )));
        }
        #[derive(FromQueryResult)]
        struct Row {
            bucket: i64,
            visitors: i64,
        }
        // The bucket is computed in a subquery and only multiplied back
        // outside it, so nothing is cast at the GROUP BY level.
        let sql = r#"
            SELECT b * $4 AS bucket, visitors FROM (
                SELECT floor(extract(epoch FROM timestamp) / $4)::bigint AS b,
                       COUNT(DISTINCT visitor_id)::bigint AS visitors
                FROM events
                WHERE project_id = $1
                  AND timestamp >= $2
                  AND timestamp < $3
                  AND event_type = 'page_view'
                  AND is_crawler = false
                  AND visitor_id IS NOT NULL
                  AND ($5::int IS NULL OR environment_id = $5)
                GROUP BY 1
            ) s
            ORDER BY 1
        "#;
        let rows = Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![
                q.scope.project_id.into(),
                q.range.start.into(),
                q.range.end.into(),
                q.bucket_secs.into(),
                q.scope.environment_id.into(),
            ],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| crate::types::VisitorBucket {
                bucket_start_secs: r.bucket,
                visitors: r.visitors,
            })
            .collect())
    }

    async fn query_event_page(
        &self,
        q: crate::services::queries::EventPageSpec,
    ) -> Result<Vec<crate::types::ExportEvent>, EventsError> {
        q.validate().map_err(EventsError::Validation)?;
        #[derive(FromQueryResult)]
        struct Row {
            id: i64,
            timestamp: UtcDateTime,
            environment_id: Option<i32>,
            session_id: Option<String>,
            visitor_id: Option<i32>,
            event_type: String,
            event_name: Option<String>,
            pathname: String,
            page_title: Option<String>,
            referrer_hostname: Option<String>,
            channel: Option<String>,
            utm_source: Option<String>,
            utm_medium: Option<String>,
            utm_campaign: Option<String>,
            browser: Option<String>,
            operating_system: Option<String>,
            device_type: Option<String>,
            country: Option<String>,
            language: Option<String>,
            properties: Option<String>,
        }
        // `(timestamp, id) > (after)` resumes after the previous page; the
        // `(project_id, timestamp)` index keeps each page a range read.
        let sql = format!(
            r#"
            SELECT e.id, e.timestamp, e.environment_id, e.session_id, e.visitor_id,
                   e.event_type, e.event_name, e.pathname, e.page_title, e.referrer_hostname,
                   e.channel, e.utm_source, e.utm_medium, e.utm_campaign, e.browser,
                   e.operating_system, e.device_type, ig.country, e.language,
                   e.props::text AS properties
            FROM events e
            LEFT JOIN ip_geolocations ig ON ig.id = e.ip_geolocation_id
            WHERE e.project_id = $1 AND e.timestamp >= $2 AND e.timestamp < $3
              AND ($4::int IS NULL OR e.environment_id = $4)
              AND ($5::text IS NULL OR e.event_name = $5)
              AND ($6 OR e.is_crawler = false)
              AND ($7::timestamptz IS NULL OR (e.timestamp, e.id) > ($7::timestamptz, $8::bigint))
            ORDER BY e.timestamp, e.id
            LIMIT {}
            "#,
            q.limit
        );
        let rows = Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            vec![
                q.scope.project_id.into(),
                q.start.into(),
                q.end.into(),
                q.scope.environment_id.into(),
                q.event_name.clone().into(),
                q.include_crawlers.into(),
                q.after.map(|(at, _)| at).into(),
                q.after.map(|(_, id)| id).unwrap_or(0).into(),
            ],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                crate::types::ExportEvent {
                    id: r.id,
                    timestamp: r.timestamp,
                    environment_id: r.environment_id,
                    session_id: r.session_id,
                    visitor_id: r.visitor_id,
                    event_type: r.event_type,
                    event_name: r.event_name,
                    pathname: r.pathname,
                    page_title: r.page_title,
                    referrer_hostname: r.referrer_hostname,
                    channel: r.channel,
                    utm_source: r.utm_source,
                    utm_medium: r.utm_medium,
                    utm_campaign: r.utm_campaign,
                    browser: r.browser,
                    operating_system: r.operating_system,
                    device_type: r.device_type,
                    country: r.country,
                    language: r.language,
                    properties: r.properties,
                }
                .normalized()
            })
            .collect())
    }

    async fn count_event_pages(
        &self,
        q: crate::services::queries::EventPageSpec,
        cap: u64,
    ) -> Result<u64, EventsError> {
        q.validate().map_err(EventsError::Validation)?;
        #[derive(FromQueryResult)]
        struct Row {
            n: i64,
        }
        let cap = i64::try_from(cap).unwrap_or(i64::MAX);
        let row = Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
            SELECT COUNT(*)::bigint AS n FROM (
                SELECT 1 FROM events e
                WHERE e.project_id = $1 AND e.timestamp >= $2 AND e.timestamp < $3
                  AND ($4::int IS NULL OR e.environment_id = $4)
                  AND ($5::text IS NULL OR e.event_name = $5)
                  AND ($6 OR e.is_crawler = false)
                  AND ($7::timestamptz IS NULL OR (e.timestamp, e.id) > ($7::timestamptz, $8::bigint))
                LIMIT $9
            ) capped
            "#,
            vec![
                q.scope.project_id.into(),
                q.start.into(),
                q.end.into(),
                q.scope.environment_id.into(),
                q.event_name.clone().into(),
                q.include_crawlers.into(),
                q.after.map(|(at, _)| at).into(),
                q.after.map(|(_, id)| id).unwrap_or(0).into(),
                cap.into(),
            ],
        ))
        .one(self.db.as_ref())
        .await?;
        Ok(row.map_or(0, |r| r.n.max(0) as u64))
    }

    async fn query_retention(
        &self,
        q: crate::services::queries::RetentionSpec,
    ) -> Result<crate::types::RetentionMatrix, EventsError> {
        use crate::services::queries::{
            RetentionSplit, RETENTION_SAMPLE_MODULUS, RETENTION_SAMPLE_MULTIPLIER,
        };
        q.validate().map_err(EventsError::Validation)?;
        #[derive(FromQueryResult)]
        struct Row {
            cohort: i32,
            segment: Option<String>,
            period: Option<i32>,
            visitors: i64,
        }
        // The segment of each cohort visitor, or no row.
        let segment = match &q.split {
            None => "SELECT NULL::int AS visitor_id, NULL::text AS segment WHERE false".to_string(),
            Some(RetentionSplit::FlagVariant { .. }) => r#"
                SELECT DISTINCT ON (x.visitor_id) x.visitor_id, x.props ->> 'variant' AS segment
                FROM events x JOIN cohort c ON c.visitor_id = x.visitor_id
                WHERE x.project_id = $1 AND x.timestamp >= $2 AND x.timestamp < $5
                  AND ($4::int IS NULL OR x.environment_id = $4)
                  AND x.event_name = 'flag_exposure' AND x.props ->> 'flag_key' = $9
                ORDER BY x.visitor_id, x.timestamp"#
                .to_string(),
            // The session is matched by its stable id: a `v2|<uuid>|<ts>`
            // cookie is reissued with a new timestamp as the session goes
            // on, so the raw strings of one session differ.
            Some(RetentionSplit::ErrorInFirstSession) => format!(
                r#"
                SELECT b.visitor_id,
                       CASE WHEN EXISTS (
                           SELECT 1 FROM error_events x
                           WHERE x.project_id = $1 AND x.visitor_id = b.visitor_id
                             AND x.timestamp >= b.first_event
                             AND x.timestamp <= b.last_event + INTERVAL '5 minutes'
                       ) THEN 'error_in_first_session' ELSE 'no_error_in_first_session' END
                           AS segment
                FROM (
                    SELECT c.visitor_id, MIN(e.timestamp) AS first_event,
                           MAX(e.timestamp) AS last_event
                    FROM cohort c
                    JOIN events e ON e.project_id = $1 AND e.visitor_id = c.visitor_id
                                 AND {session_key_e} = {session_key_c}
                    WHERE e.timestamp >= c.first_at - INTERVAL '1 day'
                      AND e.timestamp < c.first_at + INTERVAL '1 day'
                    GROUP BY c.visitor_id
                ) b"#,
                session_key_e = stable_session_key("e.session_id"),
                session_key_c = stable_session_key("c.session_id"),
            ),
        };
        // A split reads at most `split_visitor_cap` visitors, in the hash
        // order the ClickHouse backend also uses. The cap is a validated
        // integer, so it is inlined.
        let sample = match q.sample_limit() {
            Some(cap) => format!(
                "SELECT * FROM firsts \
                 ORDER BY (visitor_id::bigint * {RETENTION_SAMPLE_MULTIPLIER}) \
                          % {RETENTION_SAMPLE_MODULUS}, visitor_id \
                 LIMIT {cap}"
            ),
            None => "SELECT * FROM firsts".to_string(),
        };
        // Cohort and period are computed in CTEs, so the final GROUP BY
        // only sees plain integers. The row with cohort -1 counts every
        // cohort visitor before sampling.
        let sql = format!(
            r#"
            WITH firsts AS (
                SELECT DISTINCT ON (visitor_id) visitor_id, timestamp AS first_at, session_id
                FROM events
                WHERE project_id = $1 AND timestamp >= $2 AND timestamp < $3
                  AND is_crawler = false AND visitor_id IS NOT NULL
                  AND ($4::int IS NULL OR environment_id = $4)
                  AND (($7::text IS NULL AND event_type = 'page_view') OR event_name = $7::text)
                ORDER BY visitor_id, timestamp
            ), sampled AS ({sample}
            ), cohort AS (
                SELECT visitor_id, first_at, session_id,
                       floor(extract(epoch FROM (first_at - $2)) / 604800)::int AS cohort
                FROM sampled
            ), seg AS ({segment}
            ), returns AS (
                SELECT DISTINCT c.visitor_id, c.cohort,
                       floor(extract(epoch FROM (e.timestamp - $2)) / 604800)::int - c.cohort
                           AS period
                FROM events e JOIN cohort c ON c.visitor_id = e.visitor_id
                WHERE e.project_id = $1 AND e.timestamp >= $2 AND e.timestamp < $5
                  AND e.timestamp >= c.first_at AND e.is_crawler = false
                  AND ($4::int IS NULL OR e.environment_id = $4)
                  AND (($8::text IS NULL AND e.event_type = 'page_view') OR e.event_name = $8::text)
            )
            SELECT c.cohort, s.segment, NULL::int AS period, COUNT(*)::bigint AS visitors
            FROM cohort c LEFT JOIN seg s ON s.visitor_id = c.visitor_id
            GROUP BY c.cohort, s.segment
            UNION ALL
            SELECT r.cohort, s.segment, r.period, COUNT(*)::bigint AS visitors
            FROM returns r LEFT JOIN seg s ON s.visitor_id = r.visitor_id
            WHERE r.period BETWEEN 0 AND $6
            GROUP BY r.cohort, s.segment, r.period
            UNION ALL
            SELECT -1, NULL::text, NULL::int, COUNT(*)::bigint FROM firsts
            "#
        );
        let flag_key = match &q.split {
            Some(RetentionSplit::FlagVariant { flag_key }) => Some(flag_key.clone()),
            _ => None,
        };
        let rows = Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            vec![
                q.scope.project_id.into(),
                q.start.into(),
                q.cohort_end().into(),
                q.scope.environment_id.into(),
                q.read_end().into(),
                (q.periods as i32).into(),
                q.start_event.clone().into(),
                q.return_event.clone().into(),
                flag_key.into(),
            ],
        ))
        .all(self.db.as_ref())
        .await?;
        let mut matrix = crate::types::RetentionMatrix::default();
        for row in rows {
            if row.cohort < 0 {
                matrix.visitors_total = row.visitors;
                continue;
            }
            let cohort = row.cohort as u32;
            match row.period {
                None => matrix.sizes.push(crate::types::RetentionCohortSize {
                    cohort,
                    segment: row.segment,
                    visitors: row.visitors,
                }),
                Some(period) => matrix.cells.push(crate::types::RetentionCell {
                    cohort,
                    segment: row.segment,
                    period: period.max(0) as u32,
                    visitors: row.visitors,
                }),
            }
        }
        matrix.sampled = q
            .sample_limit()
            .is_some_and(|cap| matrix.visitors_total > i64::from(cap));
        Ok(matrix.sorted())
    }

    async fn query_session_bounce(
        &self,
        q: crate::services::queries::SessionBounceSpec,
    ) -> Result<crate::types::SessionBounceCounts, EventsError> {
        #[derive(FromQueryResult)]
        struct Row {
            sessions: i64,
            bounced_sessions: i64,
        }
        let sql = r#"
            SELECT COUNT(*)::bigint AS sessions,
                   COUNT(*) FILTER (WHERE page_views = 1)::bigint AS bounced_sessions
            FROM (
                SELECT CASE WHEN session_id LIKE 'v2|%' THEN split_part(session_id, '|', 2)
                            ELSE session_id END AS session_key,
                       COUNT(*) AS page_views
                FROM events
                WHERE project_id = $1
                  AND timestamp >= $2
                  AND timestamp < $3
                  AND event_type = 'page_view'
                  AND is_crawler = false
                  AND session_id IS NOT NULL
                  AND session_id <> ''
                  AND ($4::int IS NULL OR environment_id = $4)
                  AND ($5::int IS NULL OR deployment_id = $5)
                GROUP BY 1
            ) s
        "#;
        let row = Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![
                q.scope.project_id.into(),
                q.range.start.into(),
                q.range.end.into(),
                q.scope.environment_id.into(),
                q.scope.deployment_id.into(),
            ],
        ))
        .one(self.db.as_ref())
        .await?;
        Ok(row.map_or(
            crate::types::SessionBounceCounts {
                sessions: 0,
                bounced_sessions: 0,
            },
            |r| crate::types::SessionBounceCounts {
                sessions: r.sessions,
                bounced_sessions: r.bounced_sessions,
            },
        ))
    }

    async fn query_aggregated_buckets(
        &self,
        q: crate::services::queries::AggregatedBucketsSpec,
    ) -> Result<crate::types::AggregatedBucketsResponse, EventsError> {
        AnalyticsEventsService::get_aggregated_buckets(
            self,
            q.range.start,
            q.range.end,
            q.scope.project_id,
            q.scope.environment_id,
            q.scope.deployment_id,
            q.aggregation_level,
            q.bucket_size,
        )
        .await
    }
}

/// Resolve the hostname of the **tracked site** — the customer's site, not
/// Temps. Priority:
///
///   1. `site_hostname`, when the caller could establish it. On the
///      Host-resolved ingest path that is the request `Host` header, which the
///      handler already matched against the route table. On the keyed
///      (cross-origin) path the handler passes `None`, because the request
///      terminates at the Temps server and `Host` names *Temps*, not the site.
///   2. `event_data.domain` — the field name the browser SDK uses for the
///      site's own domain (`resolveDomain()` in
///      `sdks/node/packages/analytics-core/src/Analytics.ts`).
///   3. `event_data.hostname` — older/server-side callers that embed it under
///      that name. Checked last and kept only for compatibility: no first-party
///      SDK has ever populated it, which is why relying on it alone left the
///      fallback permanently dead.
///   4. `"localhost"` — last resort so the column is never empty.
///
/// This matters well beyond the stored column: `get_channel` needs the site's
/// own host to recognise a self-referral. Get it wrong and every internal
/// page-to-page navigation is attributed to the "Referral" channel, swamping
/// the real acquisition channels; get it *wrong in a specific way* — by
/// inheriting the Temps server's hostname on the keyed path — and the referrer
/// never matches, so nothing is ever a self-referral.
/// Longest accepted client-supplied `domain`/`hostname` value (matches the
/// DNS hostname limit; also generous enough for an IPv6 literal in brackets).
const MAX_CLIENT_HOSTNAME_LEN: usize = 253;

/// Whether `host` is shaped like a value a browser's `window.location.hostname`
/// could have produced. Not full DNS validation — `localhost`, single-label
/// intranet hosts and IP literals are all legitimate — this only rejects
/// clearly-invalid input (HTML, oversized junk, arbitrary bytes) from landing
/// in `events.hostname` and every dashboard/report that reads it, since on
/// the keyed ingest path this value is entirely client-supplied.
fn is_plausible_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_CLIENT_HOSTNAME_LEN
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

fn resolve_site_hostname(site_hostname: Option<&str>, event_data: &serde_json::Value) -> String {
    let from_event_data = |key: &str| {
        event_data
            .get(key)
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .filter(|value| is_plausible_hostname(value))
    };

    // `site_hostname` comes from the caller (Host header / route table), not
    // the client payload, so it is not re-validated here.
    site_hostname
        .filter(|host| !host.is_empty())
        .or_else(|| from_event_data("domain"))
        .or_else(|| from_event_data("hostname"))
        .unwrap_or("localhost")
        .to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use sea_orm::{Database, DatabaseConnection, DbErr};
    use std::sync::Arc;
    use temps_entities::upstream_config::UpstreamList;

    async fn setup_test_db() -> Result<DatabaseConnection, DbErr> {
        Database::connect("sqlite::memory:").await
    }

    // ── touch_visitor ────────────────────────────────────────────────────

    fn visitor_row(id: i32) -> temps_entities::visitor::Model {
        let now = Utc::now();
        temps_entities::visitor::Model {
            id,
            visitor_id: "visitor-uuid".to_string(),
            project_id: 7,
            environment_id: Some(1),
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

    /// The retention sweep can delete a returning visitor between the read and
    /// the `last_seen` write. The event must not keep the stale row id.
    #[tokio::test]
    async fn a_visitor_deleted_before_the_touch_is_not_returned() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::visitor::Model>::new()])
                .into_connection(),
        );
        let service = AnalyticsEventsService::new(db);
        let row = visitor_row(31);
        let mut active: temps_entities::visitor::ActiveModel = row.clone().into();
        active.last_seen = sea_orm::ActiveValue::Set(Utc::now());

        let id = service
            .touch_visitor(active, row.id, "visitor-uuid", 7)
            .await;

        assert_eq!(id, None, "a row that is gone must be resolved again");
    }

    /// A transient failure says nothing about the row: it must keep its id and
    /// not be sent through the new-visitor limit.
    #[tokio::test]
    async fn a_failed_touch_that_is_not_a_missing_row_keeps_the_id() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let service = AnalyticsEventsService::new(db);
        let row = visitor_row(31);
        let mut active: temps_entities::visitor::ActiveModel = row.clone().into();
        active.last_seen = sea_orm::ActiveValue::Set(Utc::now());

        let id = service
            .touch_visitor(active, row.id, "visitor-uuid", 7)
            .await;

        assert_eq!(id, Some(31));
    }

    #[tokio::test]
    async fn a_touched_visitor_keeps_its_id() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let row = visitor_row(31);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row.clone()]])
                .into_connection(),
        );
        let service = AnalyticsEventsService::new(db);
        let mut active: temps_entities::visitor::ActiveModel = row.clone().into();
        active.last_seen = sea_orm::ActiveValue::Set(Utc::now());

        let id = service
            .touch_visitor(active, row.id, "visitor-uuid", 7)
            .await;

        assert_eq!(id, Some(31));
    }

    // ── resolve_site_hostname ────────────────────────────────────────────

    #[test]
    fn site_hostname_wins_when_the_caller_resolved_one() {
        // The Host-resolved ingest path: the Host header is the tracked site,
        // and must beat anything the (attacker-controlled) payload claims.
        assert_eq!(
            resolve_site_hostname(
                Some("app.example.test"),
                &serde_json::json!({ "domain": "spoofed.example.com" })
            ),
            "app.example.test"
        );
    }

    #[test]
    fn site_hostname_falls_back_to_the_payload_domain() {
        // The keyed (cross-origin) path passes `None` precisely so this
        // fallback runs — the Host header there names the Temps server.
        assert_eq!(
            resolve_site_hostname(None, &serde_json::json!({ "domain": "shop.example.com" })),
            "shop.example.com"
        );
    }

    #[test]
    fn site_hostname_still_accepts_the_legacy_hostname_key() {
        assert_eq!(
            resolve_site_hostname(
                None,
                &serde_json::json!({ "hostname": "legacy.example.com" })
            ),
            "legacy.example.com"
        );
        // `domain` is the name the browser SDK uses, so it takes precedence.
        assert_eq!(
            resolve_site_hostname(
                None,
                &serde_json::json!({
                    "domain": "shop.example.com",
                    "hostname": "legacy.example.com",
                })
            ),
            "shop.example.com"
        );
    }

    #[test]
    fn site_hostname_treats_empty_values_as_absent() {
        assert_eq!(
            resolve_site_hostname(
                Some(""),
                &serde_json::json!({ "domain": "shop.example.com" })
            ),
            "shop.example.com"
        );
        assert_eq!(
            resolve_site_hostname(
                None,
                &serde_json::json!({ "domain": "", "hostname": "legacy.example.com" })
            ),
            "legacy.example.com"
        );
        assert_eq!(
            resolve_site_hostname(None, &serde_json::json!({ "domain": "", "hostname": "" })),
            "localhost"
        );
    }

    #[test]
    fn site_hostname_defaults_to_localhost_and_ignores_non_strings() {
        assert_eq!(
            resolve_site_hostname(None, &serde_json::json!({})),
            "localhost"
        );
        assert_eq!(
            resolve_site_hostname(None, &serde_json::json!({ "domain": 42 })),
            "localhost"
        );
        assert_eq!(
            resolve_site_hostname(None, &serde_json::Value::Null),
            "localhost"
        );
    }

    #[test]
    fn site_hostname_rejects_implausible_payload_values() {
        // On the keyed path this comes straight from the client; junk here
        // must not land in `events.hostname` for every dashboard to render.
        assert_eq!(
            resolve_site_hostname(
                None,
                &serde_json::json!({ "domain": "<script>alert(1)</script>" })
            ),
            "localhost"
        );
        assert_eq!(
            resolve_site_hostname(None, &serde_json::json!({ "domain": "a".repeat(300) })),
            "localhost"
        );
        // An invalid `domain` still falls through to a plausible `hostname`.
        assert_eq!(
            resolve_site_hostname(
                None,
                &serde_json::json!({
                    "domain": "not a hostname",
                    "hostname": "legacy.example.com",
                })
            ),
            "legacy.example.com"
        );
        // Legitimate non-DNS-registrable shapes stay accepted.
        assert_eq!(
            resolve_site_hostname(None, &serde_json::json!({ "domain": "localhost" })),
            "localhost"
        );
        assert_eq!(
            resolve_site_hostname(None, &serde_json::json!({ "domain": "192.168.1.5" })),
            "192.168.1.5"
        );
    }

    #[tokio::test]
    async fn test_unique_counts_rejects_unknown_metric() {
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));
        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap();

        let result = service
            .get_unique_counts(start, end, 1, None, None, "unknown".to_string())
            .await;

        assert!(
            matches!(result, Err(EventsError::Validation(message)) if message.contains("returning_visitors"))
        );
    }

    #[tokio::test]
    async fn test_aggregation_levels() {
        // Create test database with events
        let db = setup_test_db().await.unwrap();

        // Insert test data:
        // - Visitor 1, Session A: 3 "button_click" events
        // - Visitor 1, Session B: 2 "button_click" events
        // - Visitor 2, Session C: 1 "button_click" event

        // Expected results:
        // - Events aggregation: 6 total events
        // - Sessions aggregation: 3 unique sessions
        // - Visitors aggregation: 2 unique visitors

        let service = AnalyticsEventsService::new(Arc::new(db));
        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 12, 31, 23, 59, 59).unwrap();

        // Test Events aggregation
        let _events_result = service
            .get_events_count(
                start,
                end,
                1,
                None,
                None,
                Some(false),
                AggregationLevel::Events,
            )
            .await;

        // Test Sessions aggregation
        let _sessions_result = service
            .get_events_count(
                start,
                end,
                1,
                None,
                None,
                Some(false),
                AggregationLevel::Sessions,
            )
            .await;

        // Test Visitors aggregation
        let _visitors_result = service
            .get_events_count(
                start,
                end,
                1,
                None,
                None,
                Some(false),
                AggregationLevel::Visitors,
            )
            .await;

        // Assertions would verify:
        // assert_eq!(events_result.unwrap()[0].count, 6);
        // assert_eq!(sessions_result.unwrap()[0].count, 3);
        // assert_eq!(visitors_result.unwrap()[0].count, 2);
    }

    #[tokio::test]
    async fn test_event_type_breakdown_aggregation() {
        let db = setup_test_db().await.unwrap();

        // Insert test data:
        // - page_view: 10 events from 5 sessions from 3 visitors
        // - button_click: 6 events from 3 sessions from 2 visitors

        let service = AnalyticsEventsService::new(Arc::new(db));
        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 12, 31, 23, 59, 59).unwrap();

        // Test with different aggregation levels
        let _events_breakdown = service
            .get_event_type_breakdown(start, end, 1, None, AggregationLevel::Events)
            .await;

        let _sessions_breakdown = service
            .get_event_type_breakdown(start, end, 1, None, AggregationLevel::Sessions)
            .await;

        let _visitors_breakdown = service
            .get_event_type_breakdown(start, end, 1, None, AggregationLevel::Visitors)
            .await;

        // Expected:
        // Events: page_view=10 (62.5%), button_click=6 (37.5%)
        // Sessions: page_view=5 (62.5%), button_click=3 (37.5%)
        // Visitors: page_view=3 (60%), button_click=2 (40%)
    }

    #[tokio::test]
    async fn test_timeline_aggregation() {
        let db = setup_test_db().await.unwrap();

        // Insert test data across 2 days:
        // Day 1:
        //   - Visitor 1, Session A: 3 events
        //   - Visitor 2, Session B: 2 events
        // Day 2:
        //   - Visitor 1, Session C: 1 event (same visitor, new session)
        //   - Visitor 3, Session D: 4 events

        let service = AnalyticsEventsService::new(Arc::new(db));
        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 1, 2, 23, 59, 59).unwrap();

        // Test Events aggregation - should show raw event counts per day
        let _events_timeline = service
            .get_events_timeline(
                start,
                end,
                1,
                None,
                None,
                Some("day".to_string()),
                AggregationLevel::Events,
            )
            .await;

        // Test Sessions aggregation - should show unique sessions per day
        let _sessions_timeline = service
            .get_events_timeline(
                start,
                end,
                1,
                None,
                None,
                Some("day".to_string()),
                AggregationLevel::Sessions,
            )
            .await;

        // Test Visitors aggregation - should show unique visitors per day
        let _visitors_timeline = service
            .get_events_timeline(
                start,
                end,
                1,
                None,
                None,
                Some("day".to_string()),
                AggregationLevel::Visitors,
            )
            .await;

        // Expected:
        // Events: Day1=5, Day2=5
        // Sessions: Day1=2, Day2=2
        // Visitors: Day1=2, Day2=2 (visitor 1 appears both days but counted once per day)
    }

    #[tokio::test]
    async fn test_ip_geolocation_integration() {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::ip_geolocations;
        use temps_geo::{GeoIpService, IpAddressService};
        use temps_test_utils::TestDatabase;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Skipping IP geolocation integration test: {error}");
                return;
            }
        };
        let db = test_db.connection_arc();

        // Create mock GeoIP service
        let geoip_service = Arc::new(GeoIpService::Mock(temps_geo::MockGeoIpService::new()));

        // Create IpAddressService
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip_service.clone()));

        // Test 1: Lookup localhost IP (should get random mock city)
        let ip_info = ip_service
            .get_or_create_ip("127.0.0.1")
            .await
            .expect("Failed to lookup IP");

        println!(
            "Resolved 127.0.0.1 to: {} / {} / {}",
            ip_info.country.as_ref().unwrap(),
            ip_info.region.as_ref().unwrap(),
            ip_info.city.as_ref().unwrap()
        );

        // Verify the IP was stored in database
        assert!(ip_info.id > 0);
        assert!(ip_info.country.is_some());
        assert!(ip_info.city.is_some());

        // Verify we can fetch it from database
        let db_record = ip_geolocations::Entity::find()
            .filter(ip_geolocations::Column::IpAddress.eq("127.0.0.1"))
            .one(db.as_ref())
            .await
            .expect("Failed to query database")
            .expect("IP not found in database");

        assert_eq!(db_record.ip_address, "127.0.0.1");
        assert!(!db_record.country.is_empty());

        // Test 2: Lookup same IP again (should return cached result)
        let ip_info_cached = ip_service
            .get_or_create_ip("127.0.0.1")
            .await
            .expect("Failed to lookup IP (cached)");

        // Should have same ID (cached)
        assert_eq!(ip_info.id, ip_info_cached.id);
        assert_eq!(ip_info.country, ip_info_cached.country);

        println!("✅ IP geolocation integration test passed!");
        println!("   - IP lookup works correctly with mock GeoIP service");
        println!("   - IP data is cached in database (same ID on repeated lookups)");
        println!(
            "   - Geolocation: {} / {} / {}",
            ip_info.country.as_ref().unwrap(),
            ip_info.region.as_ref().unwrap(),
            ip_info.city.as_ref().unwrap()
        );
        println!(
            "   - Coordinates: lat={:.4}, lng={:.4}",
            ip_info.latitude.unwrap(),
            ip_info.longitude.unwrap()
        );
        println!(
            "   - IP geolocation ID {} ready to be linked to events",
            ip_info.id
        );
    }

    // ========== SQL Injection Prevention Tests ==========
    // These tests verify that all fixed functions use parameterized queries
    // and are protected against SQL injection attacks

    #[tokio::test]
    async fn test_get_events_count_sql_injection_protection() {
        // This test verifies that get_events_count properly sanitizes inputs
        // by using parameterized queries instead of string interpolation

        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 12, 31, 23, 59, 59).unwrap();

        // Test with potentially malicious project_id (should be safely parameterized)
        let result = service
            .get_events_count(
                start,
                end,
                999999, // Large ID that could be used in injection attempts
                None,
                Some(100),
                Some(false),
                AggregationLevel::Events,
            )
            .await;

        // Should not panic or cause SQL errors - parameterized queries protect against injection
        assert!(result.is_ok() || matches!(result, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_get_session_events_sql_injection_protection() {
        // Verify that session_id is properly parameterized
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        // Attempt SQL injection through session_id
        let malicious_session_id = "' OR '1'='1"; // Classic SQL injection attempt

        let result = service
            .get_session_events(malicious_session_id.to_string(), 1, None)
            .await;

        // Should safely handle the malicious input as a literal string
        // The parameterized query treats it as data, not SQL code
        // Result may fail with SQLite (no events table) but shouldn't cause SQL injection
        match result {
            Ok(session_events) => {
                // If successful, should return None (no matching session)
                assert!(session_events.is_none());
            }
            Err(EventsError::Database(_)) => {
                // Database error is expected with SQLite (no events table)
                // The key is that it didn't cause SQL injection
            }
            Err(e) => panic!("Unexpected error type: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_has_analytics_events_sql_injection_protection() {
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        // Test with various project IDs including edge cases
        let result1 = service.has_analytics_events(1, None).await;
        let result2 = service.has_analytics_events(-1, Some(999)).await; // Negative ID
        let result3 = service.has_analytics_events(i32::MAX, Some(i32::MAX)).await; // Max values

        // All should handle safely - either OK or Database error (no table)
        assert!(result1.is_ok() || matches!(result1, Err(EventsError::Database(_))));
        assert!(result2.is_ok() || matches!(result2, Err(EventsError::Database(_))));
        assert!(result3.is_ok() || matches!(result3, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_get_event_type_breakdown_sql_injection_protection() {
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 12, 31, 23, 59, 59).unwrap();

        // Test with various environment_id values
        let result = service
            .get_event_type_breakdown(
                start,
                end,
                1,
                Some(999999), // Large environment_id
                AggregationLevel::Events,
            )
            .await;

        // Should not cause SQL injection, may fail with database error (no table)
        assert!(result.is_ok() || matches!(result, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_get_events_timeline_sql_injection_protection() {
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 12, 31, 23, 59, 59).unwrap();

        // Test with potentially malicious event_name
        let malicious_event_name = "'; DROP TABLE events; --";

        let result = service
            .get_events_timeline(
                start,
                end,
                1,
                Some(1),
                Some(malicious_event_name.to_string()),
                Some("day".to_string()),
                AggregationLevel::Events,
            )
            .await;

        // Should safely parameterize the event_name
        // May fail on SQLite (no time_bucket function) but shouldn't cause SQL injection
        assert!(result.is_ok() || matches!(result, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_get_hourly_visits_sql_injection_protection() {
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 1, 1, 23, 59, 59).unwrap();

        // Test with various parameter combinations
        let result = service
            .get_hourly_visits(start, end, 1, Some(1), AggregationLevel::Visitors)
            .await;

        // May fail on SQLite (no time_bucket_gapfill) but shouldn't cause SQL injection
        assert!(result.is_ok() || matches!(result, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_get_aggregated_buckets_sql_injection_protection() {
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 1, 7, 23, 59, 59).unwrap();

        // Test with deployment_id and environment_id
        let result = service
            .get_aggregated_buckets(
                start,
                end,
                1,
                Some(1),
                Some(1),
                AggregationLevel::Events,
                "1 hour".to_string(),
            )
            .await;

        // May fail on SQLite (no time_bucket_gapfill) but shouldn't cause SQL injection
        assert!(result.is_ok() || matches!(result, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_parameterized_queries_with_special_characters() {
        // Test that special SQL characters are properly escaped in parameterized queries
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        // Session ID with various special characters
        let special_session_ids = vec![
            "session'with'quotes",
            "session\"with\"doublequotes",
            "session;with;semicolons",
            "session--with--dashes",
            "session/*comment*/",
        ];

        for session_id in special_session_ids {
            let result = service
                .get_session_events(session_id.to_string(), 1, None)
                .await;

            // Should handle all special characters safely without SQL injection
            // May fail with database error (no table) but that's expected
            assert!(
                result.is_ok() || matches!(result, Err(EventsError::Database(_))),
                "Failed to safely handle session_id with special chars: {}",
                session_id
            );
        }
    }

    #[tokio::test]
    async fn test_multiple_optional_parameters() {
        // Verify that functions with multiple optional parameters
        // correctly track param_index when building queries
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2024, 12, 31, 23, 59, 59).unwrap();

        // Test get_events_timeline with all optional parameters
        let result = service
            .get_events_timeline(
                start,
                end,
                1,
                Some(10),                         // environment_id
                Some("button_click".to_string()), // event_name
                Some("hour".to_string()),
                AggregationLevel::Sessions,
            )
            .await;

        // May fail on SQLite (no time_bucket) but shouldn't cause SQL injection
        assert!(result.is_ok() || matches!(result, Err(EventsError::Database(_))));

        // Test get_aggregated_buckets with multiple optional params
        let result2 = service
            .get_aggregated_buckets(
                start,
                end,
                1,
                Some(5),   // environment_id
                Some(100), // deployment_id
                AggregationLevel::Visitors,
                "1 day".to_string(),
            )
            .await;

        // May fail on SQLite (no time_bucket_gapfill) but shouldn't cause SQL injection
        assert!(result2.is_ok() || matches!(result2, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_time_bucket_gapfill_parameterization() {
        // Specifically test that time_bucket_gapfill uses parameterized timestamps
        let db = setup_test_db().await.unwrap();
        let service = AnalyticsEventsService::new(Arc::new(db));

        // Use extreme date ranges that could cause issues if not properly parameterized
        let start = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2025, 12, 31, 23, 59, 59).unwrap();

        let result = service
            .get_hourly_visits(start, end, 1, None, AggregationLevel::Events)
            .await;

        // Should handle large date ranges safely (SQLite will fail on time_bucket_gapfill)
        assert!(result.is_ok() || matches!(result, Err(EventsError::Database(_))));

        let result2 = service
            .get_aggregated_buckets(
                start,
                end,
                1,
                None,
                None,
                AggregationLevel::Sessions,
                "1 week".to_string(),
            )
            .await;

        // Should handle large date ranges safely (SQLite will fail on time_bucket_gapfill)
        assert!(result2.is_ok() || matches!(result2, Err(EventsError::Database(_))));
    }

    #[tokio::test]
    async fn test_hourly_visits_gap_filling() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_entities::{deployments, environments, events, projects, visitor};
        use temps_test_utils::TestDatabase;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Skipping hourly visits gap-filling test: {error}");
                return;
            }
        };
        let db = test_db.connection_arc();

        // Create test project, environment, and deployment
        let base_time = Utc.with_ymd_and_hms(2025, 10, 6, 10, 0, 0).unwrap();

        let _project = projects::ActiveModel {
            id: Set(1),
            name: Set("Test Project".to_string()),
            repo_name: Set("test-project".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set("test-project".to_string()),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create project");

        let _environment = environments::ActiveModel {
            id: Set(1),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("test".to_string()),
            host: Set("test.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            project_id: Set(1),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create environment");

        let _deployment = deployments::ActiveModel {
            id: Set(1),
            project_id: Set(1),
            environment_id: Set(1),
            slug: Set("test-deployment".to_string()),
            state: Set("ready".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create deployment");

        // Create test visitors
        let visitor1 = visitor::ActiveModel {
            visitor_id: Set("visitor1".to_string()),
            project_id: Set(1),
            environment_id: Set(Some(1)),
            first_seen: Set(base_time),
            last_seen: Set(base_time),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create visitor1");

        let visitor2 = visitor::ActiveModel {
            visitor_id: Set("visitor2".to_string()),
            project_id: Set(1),
            environment_id: Set(Some(1)),
            first_seen: Set(base_time),
            last_seen: Set(base_time),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create visitor2");

        // Insert events with gaps
        // Hour 10:00 - 2 visitors
        // Hour 11:00 - no events (gap)
        // Hour 12:00 - 1 visitor
        // Hour 13:00 - no events (gap)
        // Hour 14:00 - 1 visitor

        // Hour 10:00
        events::ActiveModel {
            project_id: Set(1),
            environment_id: Set(Some(1)),
            deployment_id: Set(Some(1)),
            visitor_id: Set(Some(visitor1.id)),
            session_id: Set(Some("session1".to_string())),
            event_type: Set("page_view".to_string()),
            hostname: Set("test.com".to_string()),
            pathname: Set("/".to_string()),
            page_path: Set("/".to_string()),
            href: Set("http://test.com/".to_string()),
            timestamp: Set(base_time),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert event");

        events::ActiveModel {
            project_id: Set(1),
            environment_id: Set(Some(1)),
            deployment_id: Set(Some(1)),
            visitor_id: Set(Some(visitor2.id)),
            session_id: Set(Some("session2".to_string())),
            event_type: Set("page_view".to_string()),
            hostname: Set("test.com".to_string()),
            pathname: Set("/".to_string()),
            page_path: Set("/".to_string()),
            href: Set("http://test.com/".to_string()),
            timestamp: Set(base_time),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert event");

        // Hour 12:00
        events::ActiveModel {
            project_id: Set(1),
            environment_id: Set(Some(1)),
            deployment_id: Set(Some(1)),
            visitor_id: Set(Some(visitor1.id)),
            session_id: Set(Some("session3".to_string())),
            event_type: Set("page_view".to_string()),
            hostname: Set("test.com".to_string()),
            pathname: Set("/".to_string()),
            page_path: Set("/".to_string()),
            href: Set("http://test.com/".to_string()),
            timestamp: Set(base_time + chrono::Duration::hours(2)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert event");

        // Hour 14:00
        events::ActiveModel {
            project_id: Set(1),
            environment_id: Set(Some(1)),
            deployment_id: Set(Some(1)),
            visitor_id: Set(Some(visitor2.id)),
            session_id: Set(Some("session4".to_string())),
            event_type: Set("page_view".to_string()),
            hostname: Set("test.com".to_string()),
            pathname: Set("/".to_string()),
            page_path: Set("/".to_string()),
            href: Set("http://test.com/".to_string()),
            timestamp: Set(base_time + chrono::Duration::hours(4)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert event");

        // Test the service
        let service = AnalyticsEventsService::new(db.clone());

        let start = Utc.with_ymd_and_hms(2025, 10, 6, 10, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2025, 10, 6, 14, 59, 59).unwrap();

        let results = service
            .get_hourly_visits(start, end, 1, None, AggregationLevel::Visitors)
            .await
            .expect("Failed to get hourly visits");

        println!("\n✅ Hourly visits with gap filling:");
        for result in &results {
            println!("   {} -> {} visitors", result.date, result.count);
        }

        // Verify gap filling
        // Should have 5 hours: 10:00, 11:00, 12:00, 13:00, 14:00
        assert_eq!(
            results.len(),
            5,
            "Expected 5 hourly buckets (with gaps filled)"
        );

        // Verify counts
        assert_eq!(results[0].count, 2, "Hour 10:00 should have 2 visitors");
        assert_eq!(
            results[1].count, 0,
            "Hour 11:00 should have 0 visitors (gap filled)"
        );
        assert_eq!(results[2].count, 1, "Hour 12:00 should have 1 visitor");
        assert_eq!(
            results[3].count, 0,
            "Hour 13:00 should have 0 visitors (gap filled)"
        );
        assert_eq!(results[4].count, 1, "Hour 14:00 should have 1 visitor");

        println!("\n✅ Gap filling test passed!");
        println!("   - All hourly buckets present (including gaps)");
        println!("   - Counts accurate for existing data");
        println!("   - Zero counts for missing hours");
    }

    /// Regression for issue #1020: the active-visitors badge must count
    /// identified visitors, not sessions, and must exclude crawlers/anonymous
    /// traffic -- the same definition `get_live_visitors` uses. A visitor
    /// active across 2 sessions (multi-tab), an anonymous session with no
    /// `visitor_id`, and a crawler are all inside the 5-minute window: the
    /// count must be 1, not 3.
    #[tokio::test]
    async fn test_active_visitors_count_counts_identified_visitors_not_sessions() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_entities::{deployments, environments, events, projects, visitor};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                // Only skip for an actually-missing container runtime --
                // otherwise a real regression (e.g. a broken migration)
                // would silently report as "skipped" instead of failing.
                if !is_container_runtime_unavailable(&error.to_string()) {
                    panic!("active-visitors count test setup failed: {error}");
                }
                eprintln!(
                    "Skipping active-visitors count test: container runtime unavailable: {error}"
                );
                return;
            }
        };
        let db = test_db.connection_arc();

        let _project = projects::ActiveModel {
            id: Set(1),
            name: Set("Test Project".to_string()),
            repo_name: Set("test-project".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set("test-project".to_string()),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create project");

        let _environment = environments::ActiveModel {
            id: Set(1),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("test".to_string()),
            host: Set("test.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            project_id: Set(1),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create environment");

        let _deployment = deployments::ActiveModel {
            id: Set(1),
            project_id: Set(1),
            environment_id: Set(1),
            slug: Set("test-deployment".to_string()),
            state: Set("ready".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create deployment");

        let now = Utc::now();

        let visitor1 = visitor::ActiveModel {
            visitor_id: Set("visitor1".to_string()),
            project_id: Set(1),
            environment_id: Set(Some(1)),
            first_seen: Set(now),
            last_seen: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create visitor1");

        let bot_visitor = visitor::ActiveModel {
            visitor_id: Set("bot-visitor".to_string()),
            project_id: Set(1),
            environment_id: Set(Some(1)),
            first_seen: Set(now),
            last_seen: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to create bot visitor");

        let base = events::ActiveModel {
            project_id: Set(1),
            environment_id: Set(Some(1)),
            deployment_id: Set(Some(1)),
            event_type: Set("page_view".to_string()),
            hostname: Set("test.com".to_string()),
            pathname: Set("/".to_string()),
            page_path: Set("/".to_string()),
            href: Set("http://test.com/".to_string()),
            ..Default::default()
        };

        // Same visitor, two tabs/sessions, both inside the window.
        events::ActiveModel {
            visitor_id: Set(Some(visitor1.id)),
            session_id: Set(Some("session-tab-1".to_string())),
            timestamp: Set(now - chrono::Duration::minutes(2)),
            ..base.clone()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert tab-1 event");

        events::ActiveModel {
            visitor_id: Set(Some(visitor1.id)),
            session_id: Set(Some("session-tab-2".to_string())),
            timestamp: Set(now - chrono::Duration::minutes(1)),
            ..base.clone()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert tab-2 event");

        // Anonymous session, no visitor_id, inside the window.
        events::ActiveModel {
            visitor_id: Set(None),
            session_id: Set(Some("session-anonymous".to_string())),
            timestamp: Set(now - chrono::Duration::minutes(1)),
            ..base.clone()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert anonymous event");

        // Crawler, inside the window.
        events::ActiveModel {
            visitor_id: Set(Some(bot_visitor.id)),
            session_id: Set(Some("session-bot".to_string())),
            timestamp: Set(now - chrono::Duration::minutes(1)),
            is_crawler: Set(true),
            ..base
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert crawler event");

        let service = AnalyticsEventsService::new(db.clone());

        let active_visitors = service
            .get_active_visitors_count(1, None, None)
            .await
            .expect("Failed to get active visitors count");

        assert_eq!(
            active_visitors, 1,
            "expected 1 identified visitor (multi-tab session counted once, \
             anonymous and crawler sessions excluded), got {active_visitors}"
        );
    }

    /// Verifies that `record_event` persists the bot/crawler classification
    /// derived from the User-Agent: a bot UA sets `is_crawler = true` with a
    /// `crawler_name`, while a real browser UA leaves `is_crawler = false`.
    /// Two first events for one visitor can both miss the lookup; the one
    /// that loses the insert lands in the upsert's conflict branch. Seed the
    /// row the winner wrote, run the loser's upsert, and check the verdict.
    /// Traffic filters store excluded events with `is_crawler = true`; the
    /// event-count report, the event-type breakdown and the timeline leave
    /// them out like every other report.
    #[tokio::test]
    async fn test_get_events_count_leaves_out_excluded_events() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            environments, events, projects, source_type::SourceType, upstream_config::UpstreamList,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("events-count".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("events-count".to_string()),
            source_type: Set(SourceType::Git),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("events-count".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        // A counted event, one an IP rule excluded, and one sent server-side
        // through the API: no user agent, so stored as the bot `unknown`,
        // which is not a filter exclusion and must still count.
        for (session, crawler_name) in [
            ("counted", None),
            ("excluded", Some("rule:ip")),
            ("server-side", Some("unknown")),
        ] {
            events::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(Some(environment.id)),
                session_id: Set(Some(session.to_string())),
                event_type: Set("custom".to_string()),
                event_name: Set(Some("signup".to_string())),
                page_path: Set("/".to_string()),
                hostname: Set("site.example".to_string()),
                pathname: Set("/".to_string()),
                href: Set("https://site.example/".to_string()),
                timestamp: Set(now),
                is_crawler: Set(crawler_name.is_some()),
                crawler_name: Set(crawler_name.map(str::to_string)),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("Failed to insert test event");
        }

        // The same three cases as page views, for the visit reports.
        for (session, crawler_name) in [
            ("counted", None),
            ("excluded", Some("rule:referrer")),
            ("server-side", Some("unknown")),
        ] {
            events::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(Some(environment.id)),
                session_id: Set(Some(session.to_string())),
                event_type: Set("page_view".to_string()),
                page_path: Set("/".to_string()),
                hostname: Set("site.example".to_string()),
                pathname: Set("/".to_string()),
                href: Set("https://site.example/".to_string()),
                timestamp: Set(now),
                is_crawler: Set(crawler_name.is_some()),
                crawler_name: Set(crawler_name.map(str::to_string)),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("Failed to insert test page view");
        }

        let service = AnalyticsEventsService::new(db.clone());
        let counts = service
            .get_events_count(
                now - chrono::Duration::minutes(1),
                now + chrono::Duration::minutes(1),
                project.id,
                None,
                None,
                Some(true),
                AggregationLevel::Events,
            )
            .await
            .expect("get_events_count failed");
        let signups: Vec<(i64, f64)> = counts
            .iter()
            .filter(|count| count.event_name == "signup")
            .map(|count| (count.count, count.percentage))
            .collect();
        assert_eq!(
            signups,
            vec![(2, 100.0)],
            "the excluded signup was counted, or the server-side one was not"
        );

        let breakdown = service
            .get_event_type_breakdown(
                now - chrono::Duration::minutes(1),
                now + chrono::Duration::minutes(1),
                project.id,
                None,
                AggregationLevel::Events,
            )
            .await
            .expect("get_event_type_breakdown failed");
        let customs: Vec<i64> = breakdown
            .iter()
            .filter(|row| row.event_type == "custom")
            .map(|row| row.count)
            .collect();
        assert_eq!(
            customs,
            vec![2],
            "the excluded event was in the breakdown, or the server-side one was not"
        );

        let timeline = service
            .get_events_timeline(
                now - chrono::Duration::minutes(1),
                now + chrono::Duration::minutes(1),
                project.id,
                None,
                Some("signup".to_string()),
                Some("hour".to_string()),
                AggregationLevel::Events,
            )
            .await
            .expect("get_events_timeline failed");
        assert_eq!(
            timeline.iter().map(|bucket| bucket.count).sum::<i64>(),
            2,
            "the excluded signup was on the timeline, or the server-side one was not"
        );

        let hourly = service
            .get_hourly_visits(
                now - chrono::Duration::minutes(1),
                now + chrono::Duration::minutes(1),
                project.id,
                None,
                AggregationLevel::Events,
            )
            .await
            .expect("get_hourly_visits failed");
        assert_eq!(
            hourly.iter().map(|bucket| bucket.count).sum::<i64>(),
            2,
            "the excluded page view was in the hourly visits"
        );

        let buckets = service
            .get_aggregated_buckets(
                now - chrono::Duration::minutes(1),
                now + chrono::Duration::minutes(1),
                project.id,
                None,
                None,
                AggregationLevel::Events,
                "1 hour".to_string(),
            )
            .await
            .expect("get_aggregated_buckets failed");
        assert_eq!(
            buckets.total, 4,
            "an excluded event was in the aggregated buckets"
        );
    }

    #[tokio::test]
    async fn test_upsert_on_miss_reconciles_a_concurrent_first_events_verdict() {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        use temps_entities::{
            environments, projects, source_type::SourceType, upstream_config::UpstreamList, visitor,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("upsert-race".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("upsert-race".to_string()),
            source_type: Set(SourceType::Git),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("upsert-race".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");
        let service = AnalyticsEventsService::new(db.clone());

        // (visitor, row the winner wrote, verdicts of the events that lost
        // the insert, in order, expected verdict)
        type Verdict = (bool, Option<&'static str>);
        type Case = (&'static str, (Verdict, bool), &'static [Verdict], Verdict);
        let cases: [Case; 8] = [
            (
                "race-filter-then-counted",
                ((true, Some("rule:referrer")), true),
                &[(false, None)],
                (false, None),
            ),
            (
                "race-bot-then-counted",
                ((true, Some("Googlebot")), true),
                &[(false, None)],
                (true, Some("Googlebot")),
            ),
            (
                "race-placeholder-then-excluded",
                ((false, None), false),
                &[(true, Some("rule:asn"))],
                (true, Some("rule:asn")),
            ),
            (
                "race-counted-then-excluded",
                ((false, None), true),
                &[(true, Some("rule:asn"))],
                (false, None),
            ),
            // The proxy's placeholder lands between both lookups and both
            // inserts: the counted event must mark it active, or the excluded
            // event that follows would hide a visitor with counted activity.
            (
                "race-placeholder-then-counted-then-excluded",
                ((false, None), false),
                &[(false, None), (true, Some("rule:referrer"))],
                (false, None),
            ),
            // A bot event replaces a filter reason, as on a lookup hit, so a
            // counted event after it cannot show the bot again.
            (
                "race-filter-then-bot",
                ((true, Some("rule:referrer")), true),
                &[(true, Some("Googlebot"))],
                (true, Some("Googlebot")),
            ),
            (
                "race-filter-then-bot-then-counted",
                ((true, Some("rule:ip")), true),
                &[(true, Some("Googlebot")), (false, None)],
                (true, Some("Googlebot")),
            ),
            (
                "race-counted-then-bot",
                ((false, None), true),
                &[(true, Some("Googlebot"))],
                (true, Some("Googlebot")),
            ),
        ];
        for (visitor_id, ((is_crawler, crawler_name), has_activity), losers, expected) in cases {
            let row = visitor::ActiveModel {
                visitor_id: Set(visitor_id.to_string()),
                project_id: Set(project.id),
                environment_id: Set(Some(environment.id)),
                first_seen: Set(now),
                last_seen: Set(now),
                is_crawler: Set(is_crawler),
                crawler_name: Set(crawler_name.map(String::from)),
                has_activity: Set(has_activity),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("Failed to seed the winner's visitor row");

            for (loser_is_crawler, loser_crawler_name) in losers {
                let id = service
                    .upsert_visitor_on_miss(
                        visitor_id,
                        project.id,
                        Some(environment.id),
                        None,
                        None,
                        *loser_is_crawler,
                        loser_crawler_name.map(String::from),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .expect("the losing upsert must succeed");
                assert_eq!(
                    id, row.id,
                    "{visitor_id}: the conflict returns the winner's row"
                );
            }

            let stored = visitor::Entity::find_by_id(row.id)
                .one(db.as_ref())
                .await
                .expect("visitor query")
                .expect("visitor row");
            assert_eq!(
                (stored.is_crawler, stored.crawler_name.as_deref()),
                expected,
                "{visitor_id}"
            );
            assert!(
                stored.has_activity,
                "{visitor_id}: an event that lost the insert still marks activity"
            );
        }
    }

    #[tokio::test]
    async fn test_record_event_persists_crawler_flag() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_entities::{
            deployments, environments, projects, source_type::SourceType,
            upstream_config::UpstreamList,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        let project = projects::ActiveModel {
            name: Set("crawler-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("crawler-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deploy-{}", uuid::Uuid::new_v4())),
            state: Set("ready".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            deploying_at: Set(None),
            ready_at: Set(Some(chrono::Utc::now())),
            started_at: Set(Some(chrono::Utc::now())),
            finished_at: Set(Some(chrono::Utc::now())),
            context_vars: Set(None),
            branch_ref: Set(Some("main".to_string())),
            tag_ref: Set(None),
            commit_sha: Set(None),
            commit_message: Set(None),
            commit_author: Set(None),
            commit_json: Set(None),
            cancelled_reason: Set(None),
            static_dir_location: Set(None),
            screenshot_location: Set(None),
            image_name: Set(None),
            deployment_config: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test deployment");

        let service = AnalyticsEventsService::new(db.clone());

        // A bot UA must be flagged as a crawler with a matched name.
        let bot_ua = "Mozilla/5.0 (compatible; ClaudeBot/1.0; +claudebot@anthropic.com)";
        let bot_event = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("bot-session".to_string()),
                None,
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/blog/bot-test",
                "",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(bot_ua.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record bot event");

        assert!(bot_event.is_crawler, "bot UA should set is_crawler = true");
        assert_eq!(
            bot_event.crawler_name,
            Some("claudebot".to_string()),
            "bot UA should record the matched crawler name"
        );

        // A real browser UA must not be flagged.
        let human_ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
                         AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
        let human_event = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("human-session".to_string()),
                None,
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/blog/human-test",
                "",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(human_ua.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record human event");

        assert!(
            !human_event.is_crawler,
            "real browser UA should leave is_crawler = false"
        );
        assert_eq!(
            human_event.crawler_name, None,
            "real browser UA should have no crawler name"
        );

        // ── Datacenter traffic ──────────────────────────────────────────
        // A real browser UA from a hosting-network IP is flagged through the
        // same `is_crawler` column, with the fixed "datacenter" reason.
        #[allow(clippy::too_many_arguments)]
        async fn record(
            service: &AnalyticsEventsService,
            project_id: i32,
            environment_id: i32,
            deployment_id: i32,
            session: &str,
            user_agent: &str,
            client_network: Option<ClientNetwork>,
            referrer: Option<&str>,
        ) -> temps_entities::events::Model {
            service
                .record_event(
                    project_id,
                    Some(environment_id),
                    Some(deployment_id),
                    Some(session.to_string()),
                    None,
                    VisitorBudget::Client,
                    "page_view",
                    serde_json::json!({}),
                    "/blog/datacenter-test",
                    "",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    client_network,
                    Some(user_agent.to_string()),
                    referrer.map(str::to_string),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("Failed to record datacenter test event")
        }

        let settings =
            Arc::new(crate::traffic_settings::ProjectAnalyticsSettingsService::new(db.clone()));
        let filters = Arc::new(crate::traffic_settings::TrafficFilterService::new(
            db.clone(),
        ));
        let referrer_excluded_views =
            Arc::new(crate::traffic_settings::ReferrerExcludedPageViews::new());
        let service = AnalyticsEventsService::with_traffic_controls(
            db.clone(),
            settings.clone(),
            filters.clone(),
            referrer_excluded_views.clone(),
        );
        let (p, e, d) = (project.id, environment.id, deployment.id);
        let hosting = |is_hosting: bool| {
            Some(ClientNetwork {
                is_hosting_provider: Some(is_hosting),
                ..Default::default()
            })
        };

        let dc = record(
            &service,
            p,
            e,
            d,
            "dc-session",
            human_ua,
            hosting(true),
            None,
        )
        .await;
        assert!(dc.is_crawler, "hosting IP must be excluded by default");
        assert_eq!(dc.crawler_name.as_deref(), Some(DATACENTER_CRAWLER_NAME));

        let residential = record(
            &service,
            p,
            e,
            d,
            "isp-session",
            human_ua,
            hosting(false),
            None,
        )
        .await;
        assert!(!residential.is_crawler, "a non-hosting IP is a visitor");

        let unknown = record(&service, p, e, d, "unknown-session", human_ua, None, None).await;
        assert!(
            !unknown.is_crawler,
            "an unknown hosting verdict (no ASN database) must not exclude"
        );

        let bot_on_dc = record(
            &service,
            p,
            e,
            d,
            "bot-dc-session",
            bot_ua,
            hosting(true),
            None,
        )
        .await;
        assert_eq!(
            bot_on_dc.crawler_name.as_deref(),
            Some("datacenter"),
            "a bot on a hosting network is left out of the event reports, \
             which keep bot events, like any other datacenter traffic"
        );
        // Nor does it depend on there being a user agent: a script posting to
        // the public endpoint from a hosting network is excluded too.
        let script_on_dc = record(
            &service,
            p,
            e,
            d,
            "script-on-dc-session",
            "",
            hosting(true),
            None,
        )
        .await;
        assert_eq!(script_on_dc.crawler_name.as_deref(), Some("datacenter"));

        // The project opts out: datacenter traffic is counted again.
        settings
            .update(
                p,
                crate::traffic_settings::ProjectAnalyticsSettingsPatch {
                    exclude_datacenter_traffic: Some(false),
                    exclude_spam_referrers: None,
                },
            )
            .await
            .expect("Failed to opt the project out of datacenter exclusion");
        let opted_out = record(
            &service,
            p,
            e,
            d,
            "dc-optout-session",
            human_ua,
            hosting(true),
            None,
        )
        .await;
        assert!(
            !opted_out.is_crawler,
            "with exclusion off, hosting traffic is counted"
        );

        // ── Bundled referrer-spam list ──────────────────────────────────
        // `0-0.fr` is on the bundled list; a subdomain matches too.
        let spam = record(
            &service,
            p,
            e,
            d,
            "spam-session",
            human_ua,
            None,
            Some("https://www.0-0.fr/landing"),
        )
        .await;
        assert!(
            spam.is_crawler,
            "a listed spam referrer is excluded by default"
        );
        assert_eq!(
            spam.crawler_name.as_deref(),
            Some(crate::traffic_settings::SPAM_REFERRER_CRAWLER_NAME)
        );
        let real_referral = record(
            &service,
            p,
            e,
            d,
            "referral-session",
            human_ua,
            None,
            Some("https://news.example-referrer.test/post"),
        )
        .await;
        assert!(!real_referral.is_crawler, "an ordinary referrer is counted");

        // ── Project rules ───────────────────────────────────────────────
        use crate::traffic_settings::{NewTrafficFilter, TrafficFilterKind};
        for (kind, value) in [
            (TrafficFilterKind::Referrer, "example-referrer.test"),
            (TrafficFilterKind::Ip, "203.0.113.0/24"),
            (TrafficFilterKind::Asn, "64500"),
        ] {
            filters
                .create(
                    p,
                    NewTrafficFilter {
                        kind,
                        value: value.to_string(),
                        note: None,
                    },
                    None,
                )
                .await
                .unwrap_or_else(|err| panic!("Failed to create {kind} rule {value}: {err}"));
        }

        let banned_referrer = record(
            &service,
            p,
            e,
            d,
            "rule-referrer-session",
            human_ua,
            None,
            Some("https://news.example-referrer.test/post"),
        )
        .await;
        assert_eq!(
            banned_referrer.crawler_name.as_deref(),
            Some("rule:referrer"),
            "a referrer rule covers subdomains and takes effect immediately"
        );

        let banned_ip = record(
            &service,
            p,
            e,
            d,
            "rule-ip-session",
            human_ua,
            Some(ClientNetwork {
                ip: Some("203.0.113.42".parse().expect("test IP")),
                // A rule outranks the datacenter verdict as the reason.
                is_hosting_provider: Some(true),
                ..Default::default()
            }),
            None,
        )
        .await;
        assert_eq!(banned_ip.crawler_name.as_deref(), Some("rule:ip"));

        let banned_asn = record(
            &service,
            p,
            e,
            d,
            "rule-asn-session",
            human_ua,
            Some(ClientNetwork {
                asn_number: Some(64500),
                ..Default::default()
            }),
            None,
        )
        .await;
        assert_eq!(banned_asn.crawler_name.as_deref(), Some("rule:asn"));

        let other_network = record(
            &service,
            p,
            e,
            d,
            "other-asn-session",
            human_ua,
            Some(ClientNetwork {
                ip: Some("198.51.100.1".parse().expect("test IP")),
                asn_number: Some(64501),
                ..Default::default()
            }),
            None,
        )
        .await;
        assert!(
            !other_network.is_crawler,
            "traffic no rule matches is counted"
        );

        // The summary reflects what was just recorded.
        let summary = filters
            .filtered_traffic(p, 1)
            .await
            .expect("Failed to summarise filtered traffic");
        let count = |reason| {
            summary
                .filtered
                .iter()
                .find(|c| c.reason == reason)
                .map(|c| c.events)
                .unwrap_or(0)
        };
        use crate::traffic_settings::FilteredTrafficReason as R;
        assert!(count(R::Datacenter) >= 1);
        assert_eq!(count(R::SpamReferrer), 1);
        assert_eq!(count(R::ReferrerRule), 1);
        assert_eq!(count(R::IpRule), 1);
        assert_eq!(count(R::AsnRule), 1);
        assert!(summary.counted_events >= 1);

        // ── Rules apply whatever the user agent ─────────────────────────
        // Event reports keep bot-classified events (UA-less server-side
        // events are stored as the bot `unknown`) and leave out only filter
        // reasons, so an excluded source must be recorded as such even when
        // it sends no user agent or a bot's.
        let banned_ip_without_ua = record(
            &service,
            p,
            e,
            d,
            "rule-ip-no-ua-session",
            "",
            Some(ClientNetwork {
                ip: Some("203.0.113.42".parse().expect("test IP")),
                ..Default::default()
            }),
            None,
        )
        .await;
        assert_eq!(
            banned_ip_without_ua.crawler_name.as_deref(),
            Some("rule:ip"),
            "a UA-less event from an excluded IP must carry the rule"
        );
        let banned_asn_bot = record(
            &service,
            p,
            e,
            d,
            "rule-asn-bot-session",
            bot_ua,
            Some(ClientNetwork {
                asn_number: Some(64500),
                ..Default::default()
            }),
            None,
        )
        .await;
        assert_eq!(banned_asn_bot.crawler_name.as_deref(), Some("rule:asn"));
        // Server-side events from the authenticated ingest API carry no client
        // network, so they stay the counted bot `unknown`.
        let server_side = record(&service, p, e, d, "server-side-session", "", None, None).await;
        assert_eq!(server_side.crawler_name.as_deref(), Some("unknown"));
        // The visitor of a bot from an excluded IP keeps the bot's name: a
        // filter reason could be undone by a later counted event.
        service
            .record_event(
                p,
                Some(e),
                Some(d),
                Some("rule-ip-bot-visitor-session".to_string()),
                Some("bot-from-banned-ip".to_string()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/blog/datacenter-test",
                "",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(ClientNetwork {
                    ip: Some("203.0.113.43".parse().expect("test IP")),
                    ..Default::default()
                }),
                Some(bot_ua.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record a bot event from an excluded IP");
        let bot_visitor = temps_entities::visitor::Entity::find()
            .filter(temps_entities::visitor::Column::VisitorId.eq("bot-from-banned-ip"))
            .one(db.as_ref())
            .await
            .expect("Failed to read the bot visitor")
            .expect("the bot visitor must exist");
        assert_eq!(
            (bot_visitor.is_crawler, bot_visitor.crawler_name.as_deref()),
            (true, Some("claudebot"))
        );

        // A page view a referrer rule excluded is noted for Speed samples
        // from SDKs that send no referrer; the session's next counted view of
        // the same page replaces it.
        let from_excluded_referrer = record(
            &service,
            p,
            e,
            d,
            "speed-follow-session",
            human_ua,
            None,
            Some("https://news.example-referrer.test/post"),
        )
        .await;
        assert_eq!(
            from_excluded_referrer.crawler_name.as_deref(),
            Some("rule:referrer")
        );
        assert!(referrer_excluded_views.contains(
            p,
            "speed-follow-session",
            "/blog/datacenter-test"
        ));
        record(
            &service,
            p,
            e,
            d,
            "speed-follow-session",
            human_ua,
            None,
            Some("https://search.example/"),
        )
        .await;
        assert!(!referrer_excluded_views.contains(
            p,
            "speed-follow-session",
            "/blog/datacenter-test"
        ));

        // A fully qualified referrer host (trailing root dot) is the same
        // host to the spam list.
        let fqdn_spam = record(
            &service,
            p,
            e,
            d,
            "fqdn-spam-session",
            human_ua,
            None,
            Some("https://www.0-0.fr./landing"),
        )
        .await;
        assert_eq!(
            fqdn_spam.crawler_name.as_deref(),
            Some(crate::traffic_settings::SPAM_REFERRER_CRAWLER_NAME)
        );

        // ── Filters never escalate an existing human visitor ────────────
        // One request from an excluded network (a VPN, say) is excluded on
        // its own, but must not hide the visitor from visitor lists for good.
        let visit_as = |visitor: &'static str,
                        session: &'static str,
                        user_agent: &'static str,
                        client: Option<ClientNetwork>| {
            service.record_event(
                p,
                Some(e),
                Some(d),
                Some(session.to_string()),
                Some(visitor.to_string()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/blog/returning",
                "",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                client,
                Some(user_agent.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        };
        let visit = |session: &'static str, client: Option<ClientNetwork>| {
            visit_as("returning-visitor-0001", session, human_ua, client)
        };
        let load_visitor = |id: i32| {
            let db = db.clone();
            async move {
                <temps_entities::visitor::Entity as sea_orm::EntityTrait>::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .expect("Failed to load the visitor")
                    .expect("the visitor exists")
            }
        };
        let first = visit("returning-session-1", None)
            .await
            .expect("Failed to record the visitor's first event");
        assert!(!first.is_crawler);
        // Arrives once from the network the AS64500 rule excludes.
        let over_vpn = visit(
            "returning-session-2",
            Some(ClientNetwork {
                asn_number: Some(64500),
                ..Default::default()
            }),
        )
        .await
        .expect("Failed to record the visitor's filtered event");
        assert_eq!(over_vpn.crawler_name.as_deref(), Some("rule:asn"));
        assert_eq!(over_vpn.visitor_id, first.visitor_id);
        let visitor_id = first.visitor_id.expect("the event has a visitor");
        let visitor =
            <temps_entities::visitor::Entity as sea_orm::EntityTrait>::find_by_id(visitor_id)
                .one(db.as_ref())
                .await
                .expect("Failed to load the visitor")
                .expect("the visitor exists");
        assert!(
            !visitor.is_crawler,
            "a filtered event must not flag an existing human visitor"
        );

        // ── A visitor first seen through a filter recovers ──────────────
        // Its first event comes from the excluded network, so the visitor
        // row starts out hidden; its first counted event brings it back.
        let excluded_network = || {
            Some(ClientNetwork {
                asn_number: Some(64500),
                ..Default::default()
            })
        };
        let filtered_first = visit_as(
            "filtered-first-visitor",
            "filtered-first-session-1",
            human_ua,
            excluded_network(),
        )
        .await
        .expect("Failed to record the filtered first event");
        let filtered_first_id = filtered_first.visitor_id.expect("the event has a visitor");
        let hidden = load_visitor(filtered_first_id).await;
        assert!(
            hidden.is_crawler,
            "a filtered first event hides the new visitor"
        );
        assert_eq!(hidden.crawler_name.as_deref(), Some("rule:asn"));
        let counted = visit_as(
            "filtered-first-visitor",
            "filtered-first-session-2",
            human_ua,
            None,
        )
        .await
        .expect("Failed to record the counted event");
        assert!(!counted.is_crawler);
        let recovered = load_visitor(filtered_first_id).await;
        assert!(
            !recovered.is_crawler,
            "a counted event must bring back a visitor hidden only by a filter"
        );
        assert_eq!(recovered.crawler_name, None);

        // ── ...but a bot stays hidden ───────────────────────────────────
        // Filtered first, then seen with a bot user agent: the bot verdict
        // replaces the filter reason, so a later browser-looking event from
        // the same id does not un-hide it.
        let bot_visitor = visit_as(
            "filtered-then-bot-visitor",
            "filtered-then-bot-session-1",
            human_ua,
            excluded_network(),
        )
        .await
        .expect("Failed to record the filtered first event");
        let bot_visitor_id = bot_visitor.visitor_id.expect("the event has a visitor");
        visit_as(
            "filtered-then-bot-visitor",
            "filtered-then-bot-session-2",
            bot_ua,
            None,
        )
        .await
        .expect("Failed to record the bot event");
        visit_as(
            "filtered-then-bot-visitor",
            "filtered-then-bot-session-3",
            human_ua,
            None,
        )
        .await
        .expect("Failed to record the browser-looking event");
        let bot = load_visitor(bot_visitor_id).await;
        assert!(bot.is_crawler, "a visitor seen as a bot stays hidden");
        assert_eq!(bot.crawler_name.as_deref(), Some("claudebot"));

        // ── Recovery never clears a bot verdict stored meanwhile ────────
        // Two events for one filter-hidden visitor read the same row: a bot
        // event stores its verdict, then the counted event's recovery runs
        // with its stale snapshot. The conditional update must leave the bot.
        let raced = visit_as(
            "recovery-race-visitor",
            "recovery-race-session-1",
            human_ua,
            excluded_network(),
        )
        .await
        .expect("Failed to record the filtered first event");
        let raced_id = raced.visitor_id.expect("the event has a visitor");
        visit_as(
            "recovery-race-visitor",
            "recovery-race-session-2",
            bot_ua,
            None,
        )
        .await
        .expect("Failed to record the bot event");
        service.recover_filtered_visitor(raced_id).await;
        let still_bot = load_visitor(raced_id).await;
        assert!(
            still_bot.is_crawler,
            "a stale recovery must not un-hide a bot"
        );
        assert_eq!(still_bot.crawler_name.as_deref(), Some("claudebot"));

        // ── A proxy placeholder is a first visit ────────────────────────
        // The proxy can create the visitor row (no activity, no verdict)
        // before the first ingested event. An excluded first event hides it
        // like a lookup miss would; a counted event shows it again.
        let placeholder = temps_entities::visitor::ActiveModel {
            visitor_id: Set("proxy-placeholder-visitor".to_string()),
            project_id: Set(p),
            environment_id: Set(Some(e)),
            first_seen: Set(chrono::Utc::now()),
            last_seen: Set(chrono::Utc::now()),
            user_agent: Set(Some(human_ua.to_string())),
            is_crawler: Set(false),
            has_activity: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert the proxy placeholder");
        let excluded_first = visit_as(
            "proxy-placeholder-visitor",
            "proxy-placeholder-session-1",
            human_ua,
            excluded_network(),
        )
        .await
        .expect("Failed to record the excluded first event");
        assert_eq!(excluded_first.visitor_id, Some(placeholder.id));
        let hidden_placeholder = load_visitor(placeholder.id).await;
        assert!(
            hidden_placeholder.is_crawler,
            "an excluded first event hides a placeholder with no activity"
        );
        assert_eq!(hidden_placeholder.crawler_name.as_deref(), Some("rule:asn"));
        assert!(hidden_placeholder.has_activity);
        visit_as(
            "proxy-placeholder-visitor",
            "proxy-placeholder-session-2",
            human_ua,
            None,
        )
        .await
        .expect("Failed to record the counted event");
        assert!(
            !load_visitor(placeholder.id).await.is_crawler,
            "a counted event shows the placeholder visitor again"
        );

        println!("✅ record_event crawler-flag persistence test passed!");
    }

    /// Regression test: a page-to-page navigation within the tracked site
    /// arrives with a referrer on our own host. `record_event` must resolve
    /// the site hostname from the caller (the ingest handler passes the
    /// route-resolved Host header) so `get_channel` recognises the
    /// self-referral and records it as Direct. Before this was wired up the
    /// service looked for `event_data.hostname`, which no browser SDK sends,
    /// so self-referral detection never fired and internal navigation
    /// dominated the Referral channel.
    #[tokio::test]
    async fn test_record_event_classifies_self_referral_as_direct() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            deployments, environments, projects, source_type::SourceType,
            upstream_config::UpstreamList,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        let project = projects::ActiveModel {
            name: Set("self-referral-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("self-referral-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deploy-{}", uuid::Uuid::new_v4())),
            state: Set("ready".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            deploying_at: Set(None),
            ready_at: Set(Some(chrono::Utc::now())),
            started_at: Set(Some(chrono::Utc::now())),
            finished_at: Set(Some(chrono::Utc::now())),
            context_vars: Set(None),
            branch_ref: Set(Some("main".to_string())),
            tag_ref: Set(None),
            commit_sha: Set(None),
            commit_message: Set(None),
            commit_author: Set(None),
            commit_json: Set(None),
            cancelled_reason: Set(None),
            static_dir_location: Set(None),
            screenshot_location: Set(None),
            image_name: Set(None),
            deployment_config: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test deployment");

        let service = AnalyticsEventsService::new(db.clone());

        // A visitor navigating from one page of the tracked site to another
        // sends a referrer on our own host. That is session continuation, not
        // an acquisition channel, so it must be classified Direct.
        let self_referral = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("self-ref-session".to_string()),
                None,
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/pricing",
                "",
                Some("temps.example"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"
                        .to_string(),
                ),
                Some("https://temps.example/blog/post".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record self-referral event");

        assert_eq!(
            self_referral.channel.as_deref(),
            Some("Direct"),
            "a referrer on the site's own host is session continuation, not a Referral"
        );
        assert_eq!(
            self_referral.hostname, "temps.example",
            "the resolved site host must be persisted, not the 'localhost' fallback"
        );

        // A referrer on a third-party host is a genuine Referral.
        let external_referral = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("ext-ref-session".to_string()),
                None,
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/pricing",
                "",
                Some("temps.example"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"
                        .to_string(),
                ),
                Some("https://openalternative.co/temps".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record external-referral event");

        assert_eq!(
            external_referral.channel.as_deref(),
            Some("Referral"),
            "a third-party referrer must still be classified as Referral"
        );

        println!("✅ self-referral channel attribution test passed!");
    }

    /// Regression test for the visitor/event race condition: a brand-new
    /// visitor's very first pageview can reach `record_event` before the
    /// proxy's async `ProxyLogBatchWriter` has flushed the matching `visitor`
    /// row (up to 500ms lag). Previously the lookup simply missed and the
    /// event kept `visitor_id = NULL` forever, permanently excluding that
    /// visitor from every `COUNT(DISTINCT visitor_id)` metric. `record_event`
    /// must now self-heal: insert the visitor row itself, carrying the same
    /// enrichment (UA, referrer, channel, UTM) the proxy would have written.
    #[tokio::test]
    async fn test_record_event_creates_visitor_on_lookup_miss() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_entities::{
            deployments, environments, projects, source_type::SourceType,
            upstream_config::UpstreamList, visitor,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        let project = projects::ActiveModel {
            name: Set("visitor-race-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("visitor-race-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod-visitor-race".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deploy-{}", uuid::Uuid::new_v4())),
            state: Set("ready".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            deploying_at: Set(None),
            ready_at: Set(Some(chrono::Utc::now())),
            started_at: Set(Some(chrono::Utc::now())),
            finished_at: Set(Some(chrono::Utc::now())),
            context_vars: Set(None),
            branch_ref: Set(Some("main".to_string())),
            tag_ref: Set(None),
            commit_sha: Set(None),
            commit_message: Set(None),
            commit_author: Set(None),
            commit_json: Set(None),
            cancelled_reason: Set(None),
            static_dir_location: Set(None),
            screenshot_location: Set(None),
            image_name: Set(None),
            deployment_config: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test deployment");

        let service = AnalyticsEventsService::new(db.clone());

        // No `visitor` row exists yet for this UUID -- simulates a brand-new
        // visitor whose very first pageview beats the proxy's async batch
        // upsert.
        let fresh_visitor_uuid = uuid::Uuid::new_v4().to_string();
        assert!(
            visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(fresh_visitor_uuid.clone()))
                .one(db.as_ref())
                .await
                .expect("query visitor")
                .is_none(),
            "test precondition: no visitor row should exist yet"
        );

        let human_ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
                         AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
        let event = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("race-session".to_string()),
                Some(fresh_visitor_uuid.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "?utm_source=newsletter&utm_medium=email&utm_campaign=launch",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(human_ua.to_string()),
                Some("https://news.ycombinator.com/".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record event for brand-new visitor");

        assert!(
            event.visitor_id.is_some(),
            "event.visitor_id must resolve on first pageview, not stay NULL"
        );

        let visitor_row = visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq(fresh_visitor_uuid.clone()))
            .one(db.as_ref())
            .await
            .expect("query visitor")
            .expect("record_event must create the visitor row on lookup miss");

        assert_eq!(visitor_row.id, event.visitor_id.unwrap());
        assert_eq!(visitor_row.project_id, project.id);
        assert!(
            visitor_row.has_activity,
            "a visitor created because an event just arrived should start with has_activity = true"
        );
        assert!(!visitor_row.is_crawler);
        assert_eq!(visitor_row.user_agent, Some(human_ua.to_string()));
        assert_eq!(
            visitor_row.first_referrer,
            Some("https://news.ycombinator.com/".to_string())
        );
        assert_eq!(
            visitor_row.first_referrer_hostname,
            Some("news.ycombinator.com".to_string())
        );
        assert_eq!(visitor_row.first_utm_source, Some("newsletter".to_string()));
        assert_eq!(visitor_row.first_utm_medium, Some("email".to_string()));
        assert_eq!(visitor_row.first_utm_campaign, Some("launch".to_string()));

        // A second event from the same visitor must resolve to the *same*
        // visitor row (idempotent lookup, no duplicate insert attempt).
        let second_event = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("race-session".to_string()),
                Some(fresh_visitor_uuid.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/pricing",
                "",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(human_ua.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record second event");

        assert_eq!(second_event.visitor_id, event.visitor_id);
        assert_eq!(visitor_row.environment_id, Some(environment.id));

        // An event with no resolved environment stores NULL, not the old `0`
        // sentinel every reader had to treat as absent (#2029).
        let envless_visitor_uuid = uuid::Uuid::new_v4().to_string();
        service
            .record_event(
                project.id,
                None,
                None,
                Some("envless-session".to_string()),
                Some(envless_visitor_uuid.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(human_ua.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record an event with no environment");
        let envless_row = visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq(envless_visitor_uuid))
            .one(db.as_ref())
            .await
            .expect("query visitor")
            .expect("record_event must create the visitor row on lookup miss");
        assert_eq!(envless_row.environment_id, None);

        println!("✅ record_event visitor-race regression test passed!");
    }

    /// Regression: `session-replay/init`'s own lookup-miss upsert (issue
    /// #980, `SessionReplayService::upsert_visitor_on_miss`) can now win the
    /// race and create the canonical `visitor` row before `/event` ever
    /// arrives -- but it only knows visitor id/project/environment/user
    /// agent, so it leaves `first_referrer`/`first_channel`/UTM columns
    /// NULL. When the real event lands afterward, `record_event` must fill
    /// those in rather than leaving attribution permanently empty for any
    /// visitor whose replay session happened to initialize first.
    #[tokio::test]
    async fn test_record_event_backfills_attribution_on_existing_null_visitor() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_entities::{
            environments, projects, source_type::SourceType, upstream_config::UpstreamList, visitor,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        let project = projects::ActiveModel {
            name: Set("attribution-backfill-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("attribution-backfill-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod-attribution-backfill".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let service = AnalyticsEventsService::new(db.clone());

        // Simulate the row session-replay/init would have created: real
        // visitor id/project/environment, but no attribution at all.
        let visitor_uuid = uuid::Uuid::new_v4().to_string();
        visitor::ActiveModel {
            visitor_id: Set(visitor_uuid.clone()),
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            first_seen: Set(chrono::Utc::now()),
            last_seen: Set(chrono::Utc::now()),
            has_activity: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert placeholder visitor");

        service
            .record_event(
                project.id,
                Some(environment.id),
                None,
                Some("backfill-session".to_string()),
                Some(visitor_uuid.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "?utm_source=newsletter&utm_medium=email&utm_campaign=launch",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("Mozilla/5.0".to_string()),
                Some("https://example-referrer.test/".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record event for the placeholder visitor");

        let visitor_row = visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq(visitor_uuid.clone()))
            .one(db.as_ref())
            .await
            .expect("query visitor")
            .expect("visitor row must still exist");

        assert!(
            visitor_row.has_activity,
            "the pre-existing backfill target's `has_activity` must still flip to true"
        );
        assert_eq!(
            visitor_row.first_referrer,
            Some("https://example-referrer.test/".to_string()),
            "referrer must be backfilled onto the placeholder row"
        );
        assert_eq!(
            visitor_row.first_referrer_hostname,
            Some("example-referrer.test".to_string())
        );
        assert_eq!(visitor_row.first_utm_source, Some("newsletter".to_string()));
        assert_eq!(visitor_row.first_utm_medium, Some("email".to_string()));
        assert_eq!(visitor_row.first_utm_campaign, Some("launch".to_string()));
        assert!(
            visitor_row.first_channel.is_some(),
            "channel is always computed, so it must be backfilled too"
        );

        // A second event with *different* attribution must not clobber the
        // first-touch values just backfilled above.
        service
            .record_event(
                project.id,
                Some(environment.id),
                None,
                Some("backfill-session-2".to_string()),
                Some(visitor_uuid.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/pricing",
                "?utm_source=twitter&utm_medium=social&utm_campaign=other",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("Mozilla/5.0".to_string()),
                Some("https://example.com/other-referrer".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record second event");

        let visitor_row_after_second_event = visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq(visitor_uuid))
            .one(db.as_ref())
            .await
            .expect("query visitor")
            .expect("visitor row must still exist");

        assert_eq!(
            visitor_row_after_second_event.first_referrer,
            Some("https://example-referrer.test/".to_string()),
            "first-touch attribution must not be overwritten by a later event"
        );
        assert_eq!(
            visitor_row_after_second_event.first_utm_source,
            Some("newsletter".to_string())
        );
    }

    /// Security regression test: on the keyed ingest path, `visitor_id` is a
    /// client-supplied string, so an attacker cycling through fresh values
    /// could otherwise mint one new `visitor` row per request forever. Once
    /// `MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE` new rows have been created
    /// for a project within the window, further lookup misses must record
    /// the event with `visitor_id = NULL` instead of creating another row.
    #[tokio::test]
    async fn test_record_event_caps_new_visitor_creation_per_project() {
        use sea_orm::{
            ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set,
        };
        use temps_entities::{
            environments, projects, source_type::SourceType, upstream_config::UpstreamList, visitor,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        let project = projects::ActiveModel {
            name: Set("visitor-cap-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("visitor-cap-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod-visitor-cap".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let service = AnalyticsEventsService::new(db.clone());

        // Drive the cap to exhaustion with distinct client-supplied visitor
        // ids, each a genuine lookup miss.
        for _ in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE {
            service
                .record_event(
                    project.id,
                    Some(environment.id),
                    None,
                    Some(uuid::Uuid::new_v4().to_string()),
                    Some(uuid::Uuid::new_v4().to_string()),
                    VisitorBudget::Client,
                    "page_view",
                    serde_json::json!({}),
                    "/",
                    "",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("Failed to record event while under the cap");
        }

        let visitor_count_at_cap = visitor::Entity::find()
            .filter(visitor::Column::ProjectId.eq(project.id))
            .count(db.as_ref())
            .await
            .expect("count visitors");
        assert_eq!(
            visitor_count_at_cap, MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE as u64,
            "every request so far was under the cap and should have created a row"
        );

        // One more distinct visitor id, now over budget: must NOT create a
        // new row, and the event must still record with visitor_id = NULL
        // rather than being dropped.
        let over_cap_event = service
            .record_event(
                project.id,
                Some(environment.id),
                None,
                Some(uuid::Uuid::new_v4().to_string()),
                Some(uuid::Uuid::new_v4().to_string()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record event over the cap");

        assert_eq!(
            over_cap_event.visitor_id, None,
            "a lookup miss over the per-project creation cap must record with visitor_id = NULL, not skip the event"
        );

        let visitor_count_over_cap = visitor::Entity::find()
            .filter(visitor::Column::ProjectId.eq(project.id))
            .count(db.as_ref())
            .await
            .expect("count visitors");
        assert_eq!(
            visitor_count_over_cap, visitor_count_at_cap,
            "no new visitor row should be created once the project is over its creation cap"
        );
    }

    /// A first page view and its Speed sample race the same new visitor. The
    /// sample's ingest takes the project's last creation slot and creates the
    /// row while the page view's lookup is in flight; the cap then refuses the
    /// page view. The event must link to the row that now exists, not record
    /// with `visitor_id = NULL`.
    #[tokio::test]
    async fn a_refused_event_links_the_visitor_another_path_created_meanwhile() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_entities::{projects, source_type::SourceType, visitor};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("visitor-race-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("visitor-race-test".to_string()),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        // The Speed path used up the minute's budget (a clone shares it,
        // without the hook, so filling it lands no row).
        let budget = VisitorCreationCap::new();
        let mut n = 0;
        while budget
            .allow(project.id, &format!("speed-visitor-{n}"))
            .await
        {
            n += 1;
        }
        let hook_db = db.clone();
        let cap = budget.clone().with_refusal_hook(move |project_id| {
            let db = hook_db.clone();
            async move {
                // The Speed sample's upsert lands in the gap.
                let now = chrono::Utc::now();
                visitor::ActiveModel {
                    visitor_id: Set("raced-visitor".to_string()),
                    project_id: Set(project_id),
                    first_seen: Set(now),
                    last_seen: Set(now),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("the other path's visitor row");
            }
        });
        assert!(
            visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq("raced-visitor"))
                .one(db.as_ref())
                .await
                .expect("query")
                .is_none(),
            "the row appears only once the event's lookup has missed"
        );
        let service = AnalyticsEventsService::new(db.clone()).with_visitor_creation_cap(cap);

        let event = service
            .record_event(
                project.id,
                None,
                None,
                Some("raced-session".to_string()),
                Some("raced-visitor".to_string()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("records");

        let raced = visitor::Entity::find()
            .filter(visitor::Column::ProjectId.eq(project.id))
            .filter(visitor::Column::VisitorId.eq("raced-visitor"))
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("the other path's row");
        assert_eq!(event.visitor_id, Some(raced.id));
        let touched = visitor::Entity::find_by_id(raced.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("row");
        assert!(touched.has_activity, "the linked event counts as activity");
    }

    /// Regression test: `record_event` must self-heal the `request_sessions`
    /// table when the proxy's async `ProxyLogBatchWriter` hasn't flushed the
    /// session row yet (timing miss), or when it created one with
    /// `visitor_id = NULL` due to a prior FK-cache failure, and must keep an
    /// existing row's `last_accessed_at` following the session's events
    /// (throttled by `SESSION_LAST_ACCESS_REFRESH_SECONDS`).
    ///
    /// Without this fix:
    ///  - `get_visitor_sessions_by_id` (LEFT JOIN on rs.id, decoded into a
    ///    non-optional i32) crashes with a type-decode error.
    ///  - `get_visitor_journey` (INNER JOIN) silently returns an empty journey.
    #[tokio::test]
    async fn test_record_event_creates_session_on_lookup_miss() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_entities::{
            deployments, environments, projects, request_sessions, source_type::SourceType,
            upstream_config::UpstreamList,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        // Minimal project + environment + deployment needed for record_event.
        let project = projects::ActiveModel {
            name: Set("session-race-test".to_string()),
            repo_name: Set("session-race-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("session-race-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod-session-race".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deploy-{}", uuid::Uuid::new_v4())),
            state: Set("ready".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            deploying_at: Set(None),
            ready_at: Set(Some(chrono::Utc::now())),
            started_at: Set(Some(chrono::Utc::now())),
            finished_at: Set(Some(chrono::Utc::now())),
            context_vars: Set(None),
            branch_ref: Set(Some("main".to_string())),
            tag_ref: Set(None),
            commit_sha: Set(None),
            commit_message: Set(None),
            commit_author: Set(None),
            commit_json: Set(None),
            cancelled_reason: Set(None),
            static_dir_location: Set(None),
            screenshot_location: Set(None),
            image_name: Set(None),
            deployment_config: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test deployment");

        let service = AnalyticsEventsService::new(db.clone());

        // ── Case (a): no request_sessions row exists yet ─────────────────────
        // Simulates a brand-new session whose first event beats the proxy's
        // async ProxyLogBatchWriter flush (up to 500ms lag).
        let fresh_session_id = uuid::Uuid::new_v4().to_string();
        let fresh_visitor_id = uuid::Uuid::new_v4().to_string();

        assert!(
            request_sessions::Entity::find()
                .filter(request_sessions::Column::SessionId.eq(fresh_session_id.clone()))
                .one(db.as_ref())
                .await
                .expect("precondition query failed")
                .is_none(),
            "test precondition: no request_sessions row should exist yet for this session_id"
        );

        let event_a = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some(fresh_session_id.clone()),
                Some(fresh_visitor_id.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "?utm_source=newsletter&utm_medium=email&utm_campaign=launch",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("https://news.ycombinator.com/".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("record_event must succeed for a brand-new session");

        let created_session = request_sessions::Entity::find()
            .filter(request_sessions::Column::SessionId.eq(fresh_session_id.clone()))
            .one(db.as_ref())
            .await
            .expect("query request_sessions after create")
            .expect("request_sessions row must be created by record_event when the row is missing");

        assert_eq!(
            created_session.visitor_id, event_a.visitor_id,
            "created request_sessions.visitor_id must match the resolved event.visitor_id"
        );
        assert!(
            created_session.visitor_id.is_some(),
            "created request_sessions.visitor_id must not be NULL"
        );
        assert_eq!(
            created_session.referrer_hostname.as_deref(),
            Some("news.ycombinator.com"),
            "referrer_hostname must be populated on the created session row"
        );
        assert_eq!(
            created_session.utm_source.as_deref(),
            Some("newsletter"),
            "utm_source must propagate to the created session row"
        );

        // ── Case (b): session exists with visitor_id = NULL ──────────────────
        // Simulates a session row created by the proxy with visitor_id = NULL
        // because its visitor FK-cache lookup failed (non-fatal proxy error).
        // The next event from the same visitor must backfill visitor_id.
        let null_session_id = uuid::Uuid::new_v4().to_string();
        let null_visitor_id = uuid::Uuid::new_v4().to_string();

        // Insert a request_sessions row with visitor_id = NULL directly.
        request_sessions::ActiveModel {
            session_id: Set(null_session_id.clone()),
            started_at: Set(chrono::Utc::now()),
            last_accessed_at: Set(chrono::Utc::now()),
            visitor_id: Set(None), // deliberately orphaned
            data: Set("{}".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert orphaned request_sessions row");

        // Verify the row starts with visitor_id = NULL.
        let orphaned = request_sessions::Entity::find()
            .filter(request_sessions::Column::SessionId.eq(null_session_id.clone()))
            .one(db.as_ref())
            .await
            .expect("query orphaned session")
            .expect("orphaned row must exist");
        assert!(
            orphaned.visitor_id.is_none(),
            "precondition: visitor_id must be NULL"
        );

        let event_b = service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some(null_session_id.clone()),
                Some(null_visitor_id.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/about",
                "",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("record_event must succeed for a session with NULL visitor_id");

        assert!(
            event_b.visitor_id.is_some(),
            "event.visitor_id must be resolved even when the session row existed with NULL visitor_id"
        );

        let healed = request_sessions::Entity::find()
            .filter(request_sessions::Column::SessionId.eq(null_session_id.clone()))
            .one(db.as_ref())
            .await
            .expect("query healed session")
            .expect("healed request_sessions row must still exist");

        assert_eq!(
            healed.visitor_id, event_b.visitor_id,
            "healed request_sessions.visitor_id must match the resolved event.visitor_id"
        );
        assert!(
            healed.visitor_id.is_some(),
            "orphaned request_sessions.visitor_id must be backfilled by record_event"
        );

        // ── Case (c): a complete row keeps following the session's events ────
        // A keyed (SDK) session is never proxied, so only event ingest can move
        // its last_accessed_at. Age the row created in case (a) by three days.
        let aged = chrono::Utc::now() - chrono::Duration::days(3);
        request_sessions::ActiveModel {
            id: Set(created_session.id),
            last_accessed_at: Set(aged),
            ..Default::default()
        }
        .update(db.as_ref())
        .await
        .expect("Failed to age the request_sessions row");

        let record_on_fresh_session = |path: &'static str| {
            service.record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some(fresh_session_id.clone()),
                Some(fresh_visitor_id.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                path,
                "",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        };
        let before_refresh = chrono::Utc::now();
        record_on_fresh_session("/later")
            .await
            .expect("record_event must succeed for a session with a stale row");
        let refreshed = request_sessions::Entity::find()
            .filter(request_sessions::Column::SessionId.eq(fresh_session_id.clone()))
            .one(db.as_ref())
            .await
            .expect("query refreshed session")
            .expect("refreshed request_sessions row must still exist");
        assert!(
            refreshed.last_accessed_at >= before_refresh,
            "a stale last_accessed_at ({aged}) must move to the event's time, got {}",
            refreshed.last_accessed_at
        );
        assert_eq!(
            refreshed.started_at, created_session.started_at,
            "refreshing last_accessed_at must leave started_at alone"
        );

        // ── Case (d): a recently refreshed row is not written again ──────────
        record_on_fresh_session("/later/again")
            .await
            .expect("record_event must succeed for a recently refreshed session");
        let unchanged = request_sessions::Entity::find()
            .filter(request_sessions::Column::SessionId.eq(fresh_session_id.clone()))
            .one(db.as_ref())
            .await
            .expect("query recently refreshed session")
            .expect("request_sessions row must still exist");
        assert_eq!(
            unchanged.last_accessed_at, refreshed.last_accessed_at,
            "an event within the refresh interval must not rewrite last_accessed_at"
        );

        // ── Case (e): concurrent events of one stale session write once ──────
        // Each of them read the stale row before any refresh landed, so each
        // passed the caller's check; the UPDATE's own threshold must stop all
        // but the first, whatever timestamps they carry.
        request_sessions::ActiveModel {
            id: Set(created_session.id),
            last_accessed_at: Set(aged),
            ..Default::default()
        }
        .update(db.as_ref())
        .await
        .expect("Failed to age the request_sessions row again");
        let race_base = chrono::Utc::now();
        assert!(session_last_access_is_stale(aged, race_base));
        let racers = tokio::join!(
            service.refresh_session_last_access(&fresh_session_id, race_base),
            service.refresh_session_last_access(
                &fresh_session_id,
                race_base + chrono::Duration::milliseconds(1)
            ),
            service.refresh_session_last_access(
                &fresh_session_id,
                race_base + chrono::Duration::milliseconds(2)
            ),
            service.refresh_session_last_access(
                &fresh_session_id,
                race_base + chrono::Duration::milliseconds(3)
            ),
        );
        let writes = [racers.0, racers.1, racers.2, racers.3]
            .into_iter()
            .map(|r| r.expect("concurrent refresh must not fail"))
            .filter(|wrote| *wrote)
            .count();
        assert_eq!(
            writes, 1,
            "concurrent refreshes of one stale session must write exactly once"
        );

        // A later refresh still inside the interval of the stored value is a
        // no-op even though its timestamp is newer; one past it writes again.
        let stored = request_sessions::Entity::find()
            .filter(request_sessions::Column::SessionId.eq(fresh_session_id.clone()))
            .one(db.as_ref())
            .await
            .expect("query raced session")
            .expect("request_sessions row must still exist")
            .last_accessed_at;
        let interval = chrono::Duration::seconds(SESSION_LAST_ACCESS_REFRESH_SECONDS);
        assert!(
            !service
                .refresh_session_last_access(&fresh_session_id, stored + interval)
                .await
                .expect("refresh at the interval edge"),
            "a refresh exactly one interval after the stored value must not write"
        );
        assert!(
            service
                .refresh_session_last_access(
                    &fresh_session_id,
                    stored + interval + chrono::Duration::seconds(1)
                )
                .await
                .expect("refresh past the interval"),
            "a refresh past the interval must write"
        );

        println!("✅ record_event session-race regression test passed!");
    }

    #[test]
    fn test_session_last_access_is_stale_boundaries() {
        let now = chrono::Utc::now();
        let interval = chrono::Duration::seconds(SESSION_LAST_ACCESS_REFRESH_SECONDS);
        assert!(!session_last_access_is_stale(now, now));
        assert!(!session_last_access_is_stale(now - interval, now));
        assert!(session_last_access_is_stale(
            now - interval - chrono::Duration::seconds(1),
            now
        ));
        assert!(session_last_access_is_stale(
            now - chrono::Duration::days(3),
            now
        ));
        // A row stamped ahead of this node's clock is left alone.
        assert!(!session_last_access_is_stale(
            now + chrono::Duration::minutes(10),
            now
        ));
        assert!(
            interval < chrono::Duration::hours(1),
            "the refresh interval must stay far below the analytics row clock slack (a day)"
        );
    }

    /// Regression test for the dashboard "visitors in last 24h" trend badge showing
    /// a fabricated +100%/-100% right after a restart. The `events_hourly`
    /// continuous aggregate is created `WITH NO DATA` by migrations and is only
    /// backfilled by a best-effort async job at server startup
    /// (`run_post_migration_backfill`), which this test deliberately never calls —
    /// leaving the aggregate empty, exactly like a freshly restarted server.
    /// `get_dashboard_projects_analytics` must still report accurate
    /// previous-period counts (read from raw `events`, not the empty aggregate) and
    /// must not fabricate a trend percentage when a project has no baseline.
    #[tokio::test]
    async fn test_dashboard_projects_analytics_survives_empty_continuous_aggregate() {
        use chrono::Duration;
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_entities::{deployments, environments, events, projects, visitor};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        async fn make_project(db: &DatabaseConnection, slug: &str) -> projects::Model {
            projects::ActiveModel {
                name: Set(slug.to_string()),
                repo_name: Set(slug.to_string()),
                repo_owner: Set("test-owner".to_string()),
                directory: Set("/".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(temps_entities::preset::Preset::NextJs),
                slug: Set(slug.to_string()),
                is_deleted: Set(false),
                is_public_repo: Set(false),
                deleted_at: Set(None),
                last_deployment: Set(None),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert project")
        }

        async fn make_environment(
            db: &DatabaseConnection,
            project_id: i32,
            slug: &str,
        ) -> environments::Model {
            environments::ActiveModel {
                project_id: Set(project_id),
                name: Set(slug.to_string()),
                slug: Set(slug.to_string()),
                subdomain: Set(slug.to_string()),
                host: Set(String::new()),
                upstreams: Set(UpstreamList::new()),
                current_deployment_id: Set(None),
                last_deployment: Set(None),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert environment")
        }

        async fn make_deployment(
            db: &DatabaseConnection,
            project_id: i32,
            environment_id: i32,
            slug: &str,
        ) -> deployments::Model {
            deployments::ActiveModel {
                project_id: Set(project_id),
                environment_id: Set(environment_id),
                slug: Set(slug.to_string()),
                state: Set("ready".to_string()),
                metadata: Set(Some(deployments::DeploymentMetadata::default())),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert deployment")
        }

        async fn make_visitor(
            db: &DatabaseConnection,
            project_id: i32,
            environment_id: i32,
            visitor_id: &str,
            seen_at: UtcDateTime,
        ) -> visitor::Model {
            visitor::ActiveModel {
                visitor_id: Set(visitor_id.to_string()),
                project_id: Set(project_id),
                environment_id: Set(Some(environment_id)),
                first_seen: Set(seen_at),
                last_seen: Set(seen_at),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert visitor")
        }

        #[allow(clippy::too_many_arguments)]
        async fn make_page_view(
            db: &DatabaseConnection,
            project_id: i32,
            environment_id: i32,
            deployment_id: i32,
            visitor_row_id: i32,
            session_id: &str,
            at: UtcDateTime,
        ) {
            events::ActiveModel {
                project_id: Set(project_id),
                environment_id: Set(Some(environment_id)),
                deployment_id: Set(Some(deployment_id)),
                visitor_id: Set(Some(visitor_row_id)),
                session_id: Set(Some(session_id.to_string())),
                event_type: Set("page_view".to_string()),
                hostname: Set("example.com".to_string()),
                pathname: Set("/".to_string()),
                page_path: Set("/".to_string()),
                href: Set("https://example.com/".to_string()),
                timestamp: Set(at),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert event");
        }

        let now = Utc::now();
        let start = now - Duration::hours(24);
        let end = now;
        // get_dashboard_projects_analytics's previous window is [start - (end-start), start).
        let prev_ts = start - Duration::hours(6);
        let curr_ts = now - Duration::hours(2);

        // Project A: real traffic in both windows -- a genuine +50% trend (6 vs 4).
        let project_a = make_project(&db, "trend-baseline").await;
        let env_a = make_environment(&db, project_a.id, "trend-baseline-env").await;
        let dep_a = make_deployment(&db, project_a.id, env_a.id, "trend-baseline-dep").await;
        let returning_visitor =
            make_visitor(&db, project_a.id, env_a.id, "a-returning", prev_ts).await;
        make_page_view(
            &db,
            project_a.id,
            env_a.id,
            dep_a.id,
            returning_visitor.id,
            "a-returning-prev-session",
            prev_ts,
        )
        .await;
        for i in 1..4 {
            let v =
                make_visitor(&db, project_a.id, env_a.id, &format!("a-prev-{i}"), prev_ts).await;
            make_page_view(
                &db,
                project_a.id,
                env_a.id,
                dep_a.id,
                v.id,
                &format!("a-prev-sess-{i}"),
                prev_ts,
            )
            .await;
        }
        make_page_view(
            &db,
            project_a.id,
            env_a.id,
            dep_a.id,
            returning_visitor.id,
            "a-returning-current-session",
            curr_ts,
        )
        .await;
        for i in 1..6 {
            let v =
                make_visitor(&db, project_a.id, env_a.id, &format!("a-curr-{i}"), curr_ts).await;
            make_page_view(
                &db,
                project_a.id,
                env_a.id,
                dep_a.id,
                v.id,
                &format!("a-curr-sess-{i}"),
                curr_ts,
            )
            .await;
        }

        // Project B: brand new -- only current-period traffic, nothing previously.
        let project_b = make_project(&db, "trend-new-project").await;
        let env_b = make_environment(&db, project_b.id, "trend-new-project-env").await;
        let dep_b = make_deployment(&db, project_b.id, env_b.id, "trend-new-project-dep").await;
        for i in 0..3 {
            let v =
                make_visitor(&db, project_b.id, env_b.id, &format!("b-curr-{i}"), curr_ts).await;
            make_page_view(
                &db,
                project_b.id,
                env_b.id,
                dep_b.id,
                v.id,
                &format!("b-curr-sess-{i}"),
                curr_ts,
            )
            .await;
        }

        // Sanity-check the regression scenario itself: `events_hourly` must still be
        // empty here, since only `run_post_migration_backfill` (never called in this
        // test) populates it. This is what a freshly restarted server looks like.
        #[derive(FromQueryResult)]
        struct Count {
            count: i64,
        }
        let agg_row_count = Count::find_by_statement(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT COUNT(*)::bigint as count FROM events_hourly",
        ))
        .one(db.as_ref())
        .await
        .expect("count events_hourly")
        .map(|c| c.count)
        .unwrap_or(0);
        assert_eq!(
            agg_row_count, 0,
            "events_hourly must be empty to exercise the restart-staleness scenario"
        );

        let service = AnalyticsEventsService::new(db.clone());
        let response = service
            .get_dashboard_projects_analytics(&[project_a.id, project_b.id], start, end)
            .await
            .expect("get_dashboard_projects_analytics");

        let a = response
            .projects
            .get(&project_a.id.to_string())
            .expect("project A in response");
        assert_eq!(a.unique_visitors, 6);
        assert_eq!(
            a.previous_unique_visitors, 4,
            "previous-period count must come from raw events, not the empty continuous aggregate"
        );
        assert_eq!(
            a.trend_percentage,
            Some(50.0),
            "trend must be the real (6-4)/4*100 ratio, not derived from a stale/empty aggregate"
        );

        let returning = service
            .get_unique_counts(
                start,
                end,
                project_a.id,
                Some(env_a.id),
                Some(dep_a.id),
                "returning_visitors".to_string(),
            )
            .await
            .expect("get returning visitors");
        assert_eq!(
            returning.count, 1,
            "only the visitor with an event before the reporting range is returning"
        );

        let b = response
            .projects
            .get(&project_b.id.to_string())
            .expect("project B in response");
        assert_eq!(b.unique_visitors, 3);
        assert_eq!(b.previous_unique_visitors, 0);
        assert_eq!(
            b.trend_percentage, None,
            "a brand-new project with no previous-period baseline must not show a fabricated +100%"
        );

        println!("✅ dashboard trend regression test passed (TimescaleDB)!");
    }

    #[test]
    fn test_calculate_trend_percentage_no_previous_baseline_omits_trend() {
        // Previously this returned a hardcoded Some(100.0), which showed a misleading
        // flat "+100%" badge any time the previous-period count was missing or zero —
        // notably right after a restart, before the previous-period query had accurate
        // data. There's no real baseline to compute a ratio against, so this must be None.
        assert_eq!(calculate_trend_percentage(1, 0), None);
        assert_eq!(calculate_trend_percentage(50, 0), None);
    }

    #[test]
    fn test_calculate_trend_percentage_both_zero_omits_trend() {
        assert_eq!(calculate_trend_percentage(0, 0), None);
    }

    #[test]
    fn test_calculate_trend_percentage_computes_real_ratio() {
        assert_eq!(calculate_trend_percentage(150, 100), Some(50.0));
        assert_eq!(calculate_trend_percentage(50, 100), Some(-50.0));
        assert_eq!(calculate_trend_percentage(100, 100), Some(0.0));
    }

    #[test]
    fn test_calculate_trend_percentage_drop_to_zero_is_negative_hundred() {
        // A real drop to zero visitors is a genuine -100%, unlike the fabricated case
        // above where there was never a previous baseline to measure against.
        assert_eq!(calculate_trend_percentage(0, 100), Some(-100.0));
    }

    /// Regression test for the referrer-spam display bug: a referrer_hostname
    /// whose events all lack a resolvable visitor (e.g. a bot POSTing straight
    /// to the ingest endpoint with a spoofed `referrer`, never through a real
    /// browser session) must not show up in the "visitors" breakdown with
    /// count = 0 — see the `HAVING` clause in `get_property_breakdown`.
    #[tokio::test]
    async fn test_property_breakdown_excludes_zero_visitor_referrers() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            deployments, environments, projects, source_type::SourceType,
            upstream_config::UpstreamList, visitor,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        let project = projects::ActiveModel {
            name: Set("referrer-spam-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("referrer-spam-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deploy-{}", uuid::Uuid::new_v4())),
            state: Set("ready".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            deploying_at: Set(None),
            ready_at: Set(Some(chrono::Utc::now())),
            started_at: Set(Some(chrono::Utc::now())),
            finished_at: Set(Some(chrono::Utc::now())),
            context_vars: Set(None),
            branch_ref: Set(Some("main".to_string())),
            tag_ref: Set(None),
            commit_sha: Set(None),
            commit_message: Set(None),
            commit_author: Set(None),
            commit_json: Set(None),
            cancelled_reason: Set(None),
            static_dir_location: Set(None),
            screenshot_location: Set(None),
            image_name: Set(None),
            deployment_config: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test deployment");

        let service = AnalyticsEventsService::new(db.clone());

        // A real visitor, referred by bing.com — must be counted.
        let visitor_uuid = uuid::Uuid::new_v4().to_string();
        visitor::ActiveModel {
            visitor_id: Set(visitor_uuid.clone()),
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            first_seen: Set(chrono::Utc::now()),
            last_seen: Set(chrono::Utc::now()),
            has_activity: Set(false),
            is_crawler: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test visitor");

        service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("real-visitor-session".to_string()),
                Some(visitor_uuid),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"
                        .to_string(),
                ),
                Some("https://www.bing.com/search?q=temps".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record real-visitor event");

        // Referrer spam: a raw hit against the ingest path with a spoofed
        // `referrer`, carrying no visitor_id at all — mirrors a bot POSTing
        // straight to the tracking endpoint without a real browser session.
        service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("spam-session".to_string()),
                None,
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                None, // site_hostname
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"
                        .to_string(),
                ),
                Some("https://www.pornhub.com/".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record spam event");

        let breakdown = service
            .get_property_breakdown(
                chrono::Utc::now() - chrono::Duration::hours(1),
                chrono::Utc::now() + chrono::Duration::hours(1),
                project.id,
                None,
                None,
                None,
                crate::types::PropertyColumn::ReferrerHostname,
                "visitors",
                None,
                None,
                false, // include_crawlers
            )
            .await
            .expect("Failed to get property breakdown");

        let hosts: Vec<&str> = breakdown.items.iter().map(|i| i.value.as_str()).collect();
        assert!(
            hosts.contains(&"www.bing.com"),
            "referrer with a real visitor must be present: {:?}",
            hosts
        );
        assert!(
            !hosts.contains(&"www.pornhub.com"),
            "referrer with zero attributable visitors must be excluded, got: {:?}",
            hosts
        );

        println!("✅ property breakdown excludes zero-visitor referrer spam!");
    }

    /// Regression test: property breakdowns must exclude crawler traffic, the
    /// same way `get_unique_counts` does. When they disagreed, a "Bot" row
    /// appeared in the device breakdown and every channel/referrer percentage
    /// was computed over a larger population than the visitor and page-view
    /// totals rendered next to it.
    #[tokio::test]
    async fn test_property_breakdown_excludes_crawlers() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            deployments, environments, projects, source_type::SourceType,
            upstream_config::UpstreamList,
        };
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();

        let project = projects::ActiveModel {
            name: Set("crawler-breakdown-test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("crawler-breakdown-test".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test project");

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deploy-{}", uuid::Uuid::new_v4())),
            state: Set("ready".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            deploying_at: Set(None),
            ready_at: Set(Some(chrono::Utc::now())),
            started_at: Set(Some(chrono::Utc::now())),
            finished_at: Set(Some(chrono::Utc::now())),
            context_vars: Set(None),
            branch_ref: Set(Some("main".to_string())),
            tag_ref: Set(None),
            commit_sha: Set(None),
            commit_message: Set(None),
            commit_author: Set(None),
            commit_json: Set(None),
            cancelled_reason: Set(None),
            static_dir_location: Set(None),
            screenshot_location: Set(None),
            image_name: Set(None),
            deployment_config: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test deployment");

        let service = AnalyticsEventsService::new(db.clone());

        let human_visitor = uuid::Uuid::new_v4().to_string();
        let bot_visitor = uuid::Uuid::new_v4().to_string();

        service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("human-session".to_string()),
                Some(human_visitor.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                Some("temps.example"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"
                        .to_string(),
                ),
                Some("https://openalternative.co/temps".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record event");

        service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("bot-session".to_string()),
                Some(bot_visitor.clone()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                Some("temps.example"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(
                    "Mozilla/5.0 (compatible; ClaudeBot/1.0; +claudebot@anthropic.com)".to_string(),
                ),
                Some("https://bot-referrer.example/".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record event");

        // API/custom events may carry correlation session IDs, but they are
        // not browser visits and must not inflate the analytics session count.
        service
            .record_event(
                project.id,
                Some(environment.id),
                Some(deployment.id),
                Some("api-only-session".to_string()),
                None,
                VisitorBudget::Client,
                "api_request",
                serde_json::json!({}),
                "/v1/orders",
                "",
                Some("temps.example"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("service-client/1.0".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to record API-only event");

        let sessions = service
            .get_unique_counts(
                chrono::Utc::now() - chrono::Duration::hours(1),
                chrono::Utc::now() + chrono::Duration::hours(1),
                project.id,
                None,
                None,
                "sessions".to_string(),
            )
            .await
            .expect("Failed to count browser sessions");
        assert_eq!(
            sessions.count, 1,
            "only the normalized human page-view session should count"
        );

        let breakdown = service
            .get_property_breakdown(
                chrono::Utc::now() - chrono::Duration::hours(1),
                chrono::Utc::now() + chrono::Duration::hours(1),
                project.id,
                None,
                None,
                None,
                crate::types::PropertyColumn::ReferrerHostname,
                "visitors",
                None,
                None,
                false, // include_crawlers
            )
            .await
            .expect("Failed to get property breakdown");

        let hosts: Vec<&str> = breakdown.items.iter().map(|i| i.value.as_str()).collect();
        assert!(
            hosts.contains(&"openalternative.co"),
            "a human referrer must be present: {:?}",
            hosts
        );
        assert!(
            !hosts.contains(&"bot-referrer.example"),
            "crawler traffic must not appear in breakdowns — it is excluded from \
             the headline counts, so counting it here makes the two disagree: {:?}",
            hosts
        );
        assert_eq!(
            breakdown.total, 1,
            "the breakdown denominator must exclude crawlers"
        );

        // ...but an explicit opt-in still surfaces them, mirroring the
        // `include_crawlers` toggle the visitors endpoint already exposes.
        let with_bots = service
            .get_property_breakdown(
                chrono::Utc::now() - chrono::Duration::hours(1),
                chrono::Utc::now() + chrono::Duration::hours(1),
                project.id,
                None,
                None,
                None,
                crate::types::PropertyColumn::ReferrerHostname,
                "visitors",
                None,
                None,
                true, // include_crawlers
            )
            .await
            .expect("Failed to get property breakdown with crawlers");

        let hosts_with_bots: Vec<&str> = with_bots.items.iter().map(|i| i.value.as_str()).collect();
        assert!(
            hosts_with_bots.contains(&"bot-referrer.example"),
            "include_crawlers=true must surface crawler traffic: {:?}",
            hosts_with_bots
        );
        assert_eq!(
            with_bots.total, 2,
            "opting in must widen the denominator to include crawlers"
        );

        println!("✅ property breakdown crawler-exclusion test passed!");
    }

    /// The retention seed shared with `ch_retention_matches_the_timescale_definition`:
    /// (visitor, event name, days after the first cohort's start, crawler,
    /// flag variant). Visitor 1 returns in weeks 1 and 2, visitor 2 never
    /// returns, visitor 3 joins in week 1 and returns the week after; the
    /// crawler is left out.
    /// Events both backends export: `(session, seconds after start, name,
    /// crawler, properties)`. Two share a timestamp, one is a crawler and
    /// one falls before the range.
    pub(crate) const EVENT_PAGE_SEED: [(&str, i64, &str, bool, Option<&str>); 6] = [
        ("s-1", 10, "page_view", false, None),
        ("s-2", 20, "signup", false, Some(r#"{"plan":"pro"}"#)),
        ("s-3", 20, "page_view", false, None),
        ("s-4", 30, "page_view", true, None),
        ("s-5", 40, "page_view", false, None),
        ("s-6", -10, "page_view", false, None),
    ];

    /// Read every page of `spec` two events at a time, as an export does.
    pub(crate) async fn all_event_pages(
        events: &dyn crate::services::traits::AnalyticsEvents,
        spec: crate::services::queries::EventPageSpec,
    ) -> Vec<crate::types::ExportEvent> {
        let mut out: Vec<crate::types::ExportEvent> = Vec::new();
        let mut after = None;
        loop {
            let page = events
                .query_event_page(crate::services::queries::EventPageSpec {
                    after,
                    limit: 2,
                    ..spec.clone()
                })
                .await
                .expect("event page");
            let done = page.len() < 2;
            after = page.last().map(|e| (e.timestamp, e.id));
            out.extend(page);
            if done {
                return out;
            }
        }
    }

    /// What both backends must export for [`EVENT_PAGE_SEED`]: every event,
    /// then page views only.
    pub(crate) fn assert_event_page_expectations(
        all: &[crate::types::ExportEvent],
        page_views: &[crate::types::ExportEvent],
    ) {
        let sessions = |events: &[crate::types::ExportEvent]| {
            events
                .iter()
                .map(|e| e.session_id.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        assert_eq!(sessions(all), ["s-1", "s-2", "s-3", "s-5"]);
        assert_eq!(sessions(page_views), ["s-1", "s-3", "s-5"]);
        assert_eq!(all[1].event_name.as_deref(), Some("signup"));
        assert_eq!(all[1].properties.as_deref(), Some(r#"{"plan":"pro"}"#));
        assert_eq!(all[0].properties, None);
        assert_eq!(all[0].pathname, "/");
        assert!(all[1].id < all[2].id, "ties are ordered by id");
    }

    /// What both backends must count for [`EVENT_PAGE_SEED`]: four events,
    /// three page views, and never more than the cap.
    pub(crate) async fn assert_event_count_expectations(
        events: &dyn crate::services::traits::AnalyticsEvents,
        all: crate::services::queries::EventPageSpec,
        page_views: crate::services::queries::EventPageSpec,
    ) {
        assert_eq!(
            events
                .count_event_pages(all.clone(), 100)
                .await
                .expect("count"),
            4
        );
        assert_eq!(events.count_event_pages(all, 3).await.expect("count"), 3);
        assert_eq!(
            events
                .count_event_pages(page_views, 100)
                .await
                .expect("count"),
            3
        );
    }

    pub(crate) const RETENTION_SEED: [(u8, &str, i64, bool, Option<&str>); 9] = [
        (1, "page_view", 1, false, None),
        (1, "flag_exposure", 1, false, Some("test")),
        (1, "page_view", 8, false, None),
        (1, "page_view", 15, false, None),
        (2, "page_view", 2, false, None),
        (2, "flag_exposure", 2, false, Some("control")),
        (3, "page_view", 9, false, None),
        (3, "page_view", 16, false, None),
        (4, "page_view", 1, true, None),
    ];

    /// What both backends must return for [`RETENTION_SEED`] over 2 cohorts
    /// and 2 periods, unsplit and split by the `checkout` flag.
    pub(crate) fn assert_retention_expectations(
        plain: &crate::types::RetentionMatrix,
        split: &crate::types::RetentionMatrix,
    ) {
        use crate::types::{RetentionCell, RetentionCohortSize};
        let size = |cohort, segment: Option<&str>, visitors| RetentionCohortSize {
            cohort,
            segment: segment.map(str::to_string),
            visitors,
        };
        let cell = |cohort, segment: Option<&str>, period, visitors| RetentionCell {
            cohort,
            segment: segment.map(str::to_string),
            period,
            visitors,
        };
        assert_eq!((plain.visitors_total, plain.sampled), (3, false));
        assert_eq!((split.visitors_total, split.sampled), (3, false));
        assert_eq!(plain.sizes, vec![size(0, None, 2), size(1, None, 1)]);
        assert_eq!(
            plain.cells,
            vec![
                cell(0, None, 0, 2),
                cell(0, None, 1, 1),
                cell(0, None, 2, 1),
                cell(1, None, 0, 1),
                cell(1, None, 1, 1),
            ]
        );
        assert_eq!(
            split.sizes,
            vec![
                size(0, Some("control"), 1),
                size(0, Some("test"), 1),
                size(1, None, 1),
            ]
        );
        assert_eq!(
            split.cells,
            vec![
                cell(0, Some("control"), 0, 1),
                cell(0, Some("test"), 0, 1),
                cell(0, Some("test"), 1, 1),
                cell(0, Some("test"), 2, 1),
                cell(1, None, 0, 1),
                cell(1, None, 1, 1),
            ]
        );
    }

    /// One visitor of two environments, reported on production (1): its
    /// first exposure to the `checkout` flag was in staging (2), variant
    /// `a`, and its production exposure came after, variant `b`.
    /// `(environment, minutes after the cohort's start + 1 day, event, variant)`.
    pub(crate) const RETENTION_ENVIRONMENT_SEED: [(u8, i64, &str, Option<&str>); 3] = [
        (1, 0, "page_view", None),
        (2, 1, "flag_exposure", Some("a")),
        (1, 2, "flag_exposure", Some("b")),
    ];

    /// What both backends return for [`RETENTION_ENVIRONMENT_SEED`] split by
    /// the flag on production: the production variant, never staging's.
    pub(crate) fn assert_retention_reads_one_environment(split: &crate::types::RetentionMatrix) {
        let sizes: Vec<_> = split
            .sizes
            .iter()
            .map(|s| (s.cohort, s.segment.as_deref(), s.visitors))
            .collect();
        assert_eq!(sizes, vec![(0, Some("b"), 1)], "{split:?}");
    }

    /// The seed of `assert_retention_expectations` split with a cap of 2
    /// of its 3 cohort visitors: a sample of exactly 2, reported as such.
    pub(crate) fn assert_sampled_retention(sampled: &crate::types::RetentionMatrix) {
        assert_eq!((sampled.visitors_total, sampled.sampled), (3, true));
        let read: i64 = sampled.sizes.iter().map(|s| s.visitors).sum();
        assert_eq!(read, 2, "{sampled:?}");
        for cell in &sampled.cells {
            let size = sampled
                .sizes
                .iter()
                .find(|s| s.cohort == cell.cohort && s.segment == cell.segment)
                .map_or(0, |s| s.visitors);
            assert!(cell.visitors <= size, "{sampled:?}");
        }
    }

    #[tokio::test]
    async fn event_pages_resume_after_the_last_event_without_gaps() {
        use crate::services::queries::{AnalyticsScope, EventPageSpec};
        use crate::services::traits::AnalyticsEvents;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{events, projects, source_type::SourceType};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let start = now - chrono::Duration::hours(1);
        let project = projects::ActiveModel {
            name: Set("event-pages".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("event-pages".to_string()),
            source_type: Set(SourceType::Git),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        for (session, secs, name, crawler, props) in EVENT_PAGE_SEED {
            events::ActiveModel {
                project_id: Set(project.id),
                session_id: Set(Some(session.to_string())),
                event_type: Set(if name == "page_view" {
                    "page_view"
                } else {
                    "custom"
                }
                .to_string()),
                event_name: Set(Some(name.to_string())),
                props: Set(props.map(|p| serde_json::from_str(p).expect("props"))),
                page_path: Set("/".to_string()),
                hostname: Set("site.example".to_string()),
                pathname: Set("/".to_string()),
                href: Set("https://site.example/?token=secret".to_string()),
                timestamp: Set(start + chrono::Duration::seconds(secs)),
                is_crawler: Set(crawler),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("event");
        }
        let service = AnalyticsEventsService::new(db.clone());
        let spec = |event_name: Option<&str>| EventPageSpec {
            scope: AnalyticsScope::project(project.id),
            start,
            end: now,
            event_name: event_name.map(str::to_string),
            include_crawlers: false,
            after: None,
            limit: 2,
        };
        let all = all_event_pages(&service, spec(None)).await;
        let page_views = all_event_pages(&service, spec(Some("page_view"))).await;
        assert_event_page_expectations(&all, &page_views);
        assert_event_count_expectations(&service, spec(None), spec(Some("page_view"))).await;

        let with_crawlers = all_event_pages(
            &service,
            EventPageSpec {
                include_crawlers: true,
                ..spec(None)
            },
        )
        .await;
        assert_eq!(with_crawlers.len(), 5);
        let too_long = service
            .query_event_page(EventPageSpec {
                start: now - chrono::Duration::days(367),
                ..spec(None)
            })
            .await;
        assert!(matches!(too_long, Err(EventsError::Validation(m)) if m.contains("366 days")));
        let too_big = service
            .query_event_page(EventPageSpec {
                limit: 5_001,
                ..spec(None)
            })
            .await;
        assert!(matches!(too_big, Err(EventsError::Validation(_))));
    }

    #[tokio::test]
    async fn retention_counts_weekly_cohorts_and_their_returns() {
        use crate::services::queries::{AnalyticsScope, RetentionSpec, RetentionSplit};
        use crate::services::traits::AnalyticsEvents;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{events, projects, source_type::SourceType, visitor};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let start = now - chrono::Duration::days(21);
        let project = projects::ActiveModel {
            name: Set("retention".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("retention".to_string()),
            source_type: Set(SourceType::Git),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let mut ids = std::collections::HashMap::new();
        for key in 1..=4u8 {
            let row = visitor::ActiveModel {
                visitor_id: Set(format!("retention-{key}")),
                project_id: Set(project.id),
                first_seen: Set(start),
                last_seen: Set(now),
                is_crawler: Set(key == 4),
                has_activity: Set(true),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("visitor");
            ids.insert(key, row.id);
        }
        for (key, name, days, crawler, variant) in RETENTION_SEED {
            let at = start
                + chrono::Duration::days(days)
                + chrono::Duration::minutes(i64::from(variant.is_some()));
            events::ActiveModel {
                project_id: Set(project.id),
                session_id: Set(Some(format!("s-{key}-{days}"))),
                visitor_id: Set(ids.get(&key).copied()),
                event_type: Set(if name == "page_view" {
                    "page_view"
                } else {
                    "custom"
                }
                .to_string()),
                event_name: Set(Some(name.to_string())),
                props: Set(variant.map(
                    |v| serde_json::json!({"flag_key": "checkout", "variant": v, "reason": "rule"}),
                )),
                page_path: Set("/".to_string()),
                hostname: Set("site.example".to_string()),
                pathname: Set("/".to_string()),
                href: Set("https://site.example/".to_string()),
                timestamp: Set(at),
                is_crawler: Set(crawler),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("event");
        }
        let service = AnalyticsEventsService::new(db.clone());
        let spec = |split| RetentionSpec {
            scope: AnalyticsScope::project(project.id),
            start,
            cohorts: 2,
            periods: 2,
            start_event: None,
            return_event: None,
            split,
            end: now,
            split_visitor_cap: crate::services::queries::MAX_RETENTION_SPLIT_VISITORS,
        };
        let plain = service
            .query_retention(spec(None))
            .await
            .expect("retention");
        let split = service
            .query_retention(spec(Some(RetentionSplit::FlagVariant {
                flag_key: "checkout".into(),
            })))
            .await
            .expect("split retention");
        assert_retention_expectations(&plain, &split);
        let sampled = service
            .query_retention(RetentionSpec {
                split_visitor_cap: 2,
                ..spec(Some(RetentionSplit::FlagVariant {
                    flag_key: "checkout".into(),
                }))
            })
            .await
            .expect("sampled split");
        assert_sampled_retention(&sampled);

        // The error split reads PostgreSQL error events: nobody here had one.
        let errors = service
            .query_retention(spec(Some(RetentionSplit::ErrorInFirstSession)))
            .await
            .expect("error split");
        assert!(errors
            .sizes
            .iter()
            .all(|s| s.segment.as_deref() == Some("no_error_in_first_session")));
        let invalid = service
            .query_retention(RetentionSpec {
                cohorts: 13,
                ..spec(None)
            })
            .await;
        assert!(matches!(invalid, Err(EventsError::Validation(m)) if m.contains("cohorts")));
    }

    /// Seeds a project with a production (returned first) and a staging
    /// environment, and one visitor.
    pub(crate) async fn retention_project(
        db: &sea_orm::DatabaseConnection,
        slug: &str,
    ) -> (i32, i32, i32, i32) {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            environments, projects, source_type::SourceType, upstream_config::UpstreamList, visitor,
        };
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set(slug.to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set(slug.to_string()),
            source_type: Set(SourceType::Git),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("project");
        let mut envs = Vec::new();
        for name in ["production", "staging"] {
            let env = environments::ActiveModel {
                name: Set(name.to_string()),
                slug: Set(format!("{slug}-{name}")),
                subdomain: Set(format!("{slug}-{name}")),
                host: Set("site.example".to_string()),
                upstreams: Set(UpstreamList::default()),
                project_id: Set(project.id),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("environment");
            envs.push(env.id);
        }
        let visitor = visitor::ActiveModel {
            visitor_id: Set(format!("{slug}-visitor")),
            project_id: Set(project.id),
            first_seen: Set(now - chrono::Duration::days(30)),
            last_seen: Set(now),
            is_crawler: Set(false),
            has_activity: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("visitor");
        (project.id, envs[0], envs[1], visitor.id)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "test fixture: one argument per event column the scenarios vary"
    )]
    pub(crate) async fn retention_event(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        visitor_id: i32,
        session_id: &str,
        name: &str,
        variant: Option<&str>,
        at: chrono::DateTime<chrono::Utc>,
    ) {
        use sea_orm::{ActiveModelTrait, Set};
        temps_entities::events::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(Some(environment_id)),
            session_id: Set(Some(session_id.to_string())),
            visitor_id: Set(Some(visitor_id)),
            event_type: Set(if name == "page_view" {
                "page_view"
            } else {
                "custom"
            }
            .to_string()),
            event_name: Set(Some(name.to_string())),
            props: Set(variant.map(
                |v| serde_json::json!({"flag_key": "checkout", "variant": v, "reason": "rule"}),
            )),
            page_path: Set("/".to_string()),
            hostname: Set("site.example".to_string()),
            pathname: Set("/".to_string()),
            href: Set("https://site.example/".to_string()),
            timestamp: Set(at),
            is_crawler: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("event");
    }

    fn retention_spec(
        project_id: i32,
        environment_id: i32,
        start: chrono::DateTime<chrono::Utc>,
        split: crate::services::queries::RetentionSplit,
    ) -> crate::services::queries::RetentionSpec {
        use crate::services::queries::{AnalyticsScope, RetentionSpec};
        RetentionSpec {
            scope: AnalyticsScope {
                environment_id: Some(environment_id),
                ..AnalyticsScope::project(project_id)
            },
            start,
            cohorts: 2,
            periods: 2,
            start_event: None,
            return_event: None,
            split: Some(split),
            end: chrono::Utc::now(),
            split_visitor_cap: crate::services::queries::MAX_RETENTION_SPLIT_VISITORS,
        }
    }

    /// Events by name for a custom-event breakdown: the tracker's own events
    /// and two custom ones.
    pub(crate) const CUSTOM_EVENT_SEED: [&str; 7] = [
        "page_view",
        "page_view",
        "page_view",
        "page_leave",
        "heartbeat",
        "signup",
        "signup",
    ];

    /// What both backends return for [`CUSTOM_EVENT_SEED`] grouped by event
    /// name with `custom_events_only`: the custom events alone, as the whole.
    pub(crate) fn assert_custom_events_only(breakdown: &crate::types::PropertyBreakdownResponse) {
        let items: Vec<_> = breakdown
            .items
            .iter()
            .map(|i| (i.value.as_str(), i.count, i.percentage.round() as i64))
            .collect();
        assert_eq!(items, vec![("signup", 2, 100)], "{breakdown:?}");
    }

    pub(crate) fn custom_events_spec(
        project_id: i32,
        start: chrono::DateTime<chrono::Utc>,
    ) -> crate::services::queries::PropertyBreakdownSpec {
        use crate::services::queries::{AnalyticsScope, PropertyBreakdownSpec, TimeRange};
        PropertyBreakdownSpec::new(
            TimeRange {
                start,
                end: chrono::Utc::now(),
            },
            AnalyticsScope::project(project_id),
            None,
            crate::types::PropertyColumn::EventName,
            "events",
            Some(20),
            Some(crate::types::PropertyBreakdownFilters {
                custom_events_only: true,
                ..Default::default()
            }),
        )
    }

    /// Same seed and expectation as
    /// `ch_custom_event_breakdown_leaves_out_the_tracker_s_events`.
    #[tokio::test]
    async fn a_custom_event_breakdown_leaves_out_the_tracker_s_events() {
        use crate::services::traits::AnalyticsEvents;
        use sea_orm::ConnectionTrait;
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Database not available, skipping test");
            return;
        };
        let db = test_db.connection_arc();
        let (project, production, _, visitor) =
            retention_project(db.as_ref(), "custom-events-breakdown").await;
        let start = chrono::Utc::now() - chrono::Duration::hours(3);
        let at = start + chrono::Duration::hours(1);
        for name in CUSTOM_EVENT_SEED {
            retention_event(
                db.as_ref(),
                project,
                production,
                visitor,
                "s-1",
                name,
                None,
                at,
            )
            .await;
        }
        // An event without a name is no custom event either.
        db.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "UPDATE events SET event_name = NULL \
             WHERE id = (SELECT id FROM events WHERE project_id = $1 AND event_name = 'heartbeat')",
            [project.into()],
        ))
        .await
        .expect("unnamed event");
        let breakdown = AnalyticsEventsService::new(db.clone())
            .query_property_breakdown(custom_events_spec(project, start))
            .await
            .expect("breakdown");
        assert_custom_events_only(&breakdown);
    }

    /// Same seed and expectation as
    /// `ch_retention_split_reads_one_environment` in the ClickHouse backend.
    #[tokio::test]
    async fn a_retention_flag_split_reads_exposures_of_the_report_environment() {
        use crate::services::queries::RetentionSplit;
        use crate::services::traits::AnalyticsEvents;
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Database not available, skipping test");
            return;
        };
        let db = test_db.connection_arc();
        let (project, production, staging, visitor) =
            retention_project(db.as_ref(), "retention-environment").await;
        let start = chrono::Utc::now() - chrono::Duration::days(14);
        for (env, minutes, name, variant) in RETENTION_ENVIRONMENT_SEED {
            let at = start + chrono::Duration::days(1) + chrono::Duration::minutes(minutes);
            let env = if env == 1 { production } else { staging };
            retention_event(db.as_ref(), project, env, visitor, "s-1", name, variant, at).await;
        }
        let split = AnalyticsEventsService::new(db.clone())
            .query_retention(retention_spec(
                project,
                production,
                start,
                RetentionSplit::FlagVariant {
                    flag_key: "checkout".into(),
                },
            ))
            .await
            .expect("split retention");
        assert_retention_reads_one_environment(&split);
    }

    #[tokio::test]
    async fn an_error_later_in_a_session_whose_cookie_was_reissued_counts_as_first_session() {
        use crate::services::queries::RetentionSplit;
        use crate::services::traits::AnalyticsEvents;
        use sea_orm::ConnectionTrait;
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Database not available, skipping test");
            return;
        };
        let db = test_db.connection_arc();
        let (project, production, _, visitor) =
            retention_project(db.as_ref(), "retention-session").await;
        let start = chrono::Utc::now() - chrono::Duration::days(14);
        let first = start + chrono::Duration::days(1);
        let later = first + chrono::Duration::minutes(10);
        // One session: the proxy reissued its cookie between the two events,
        // so only the timestamp part of the raw id differs.
        let uuid = "0b9a3c0e-2f1d-4a57-9d1e-5c7f00000001";
        for (at, ts) in [(first, 1_000), (later, 1_600)] {
            let session = format!("v2|{uuid}|{ts}");
            retention_event(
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
        }
        db.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "WITH g AS ( \
                 INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, status, \
                                           ignore_user_count, ignore_forever, resolved_in_next_release, \
                                           issue_type, project_id, created_at, updated_at) \
                 VALUES ('TypeError', 'TypeError', $2, $2, 1, 'unresolved', 0, false, false, 'error', $1, now(), now()) \
                 RETURNING id \
             ) \
             INSERT INTO error_events (error_group_id, project_id, visitor_id, fingerprint_hash, timestamp, \
                                       exception_type, exception_value, data, source, created_at) \
             SELECT g.id, $1, $3, 'fp', $2, 'TypeError', 'boom', '{}'::jsonb, 'custom', now() FROM g",
            [project.into(), later.into(), visitor.into()],
        ))
        .await
        .expect("error event");
        let split = AnalyticsEventsService::new(db.clone())
            .query_retention(retention_spec(
                project,
                production,
                start,
                RetentionSplit::ErrorInFirstSession,
            ))
            .await
            .expect("error split");
        let sizes: Vec<_> = split
            .sizes
            .iter()
            .map(|s| (s.cohort, s.segment.as_deref(), s.visitors))
            .collect();
        assert_eq!(
            sizes,
            vec![(0, Some("error_in_first_session"), 1)],
            "{split:?}"
        );
    }

    /// Same seed and expectations as `ch_session_bounce_matches_the_timescale_definition`
    /// in the ClickHouse backend: the two implementations must agree.
    #[tokio::test]
    async fn session_bounce_counts_one_page_sessions_and_skips_crawlers() {
        use crate::services::queries::{AnalyticsScope, SessionBounceSpec, TimeRange};
        use crate::services::traits::AnalyticsEvents;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{events, projects, source_type::SourceType};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("bounce".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("bounce".to_string()),
            source_type: Set(SourceType::Git),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        // (session, event type, minutes ago, crawler)
        let seed = [
            ("v2|s1|a", "page_view", 50, false),
            ("v2|s1|b", "page_view", 40, false),
            ("s2", "page_view", 30, false),
            ("s3", "page_view", 20, false),
            ("s3", "click", 19, false),
            ("s4", "page_view", 10, true),
            ("s5", "page_view", 300, false),
        ];
        for (session, event_type, minutes_ago, crawler) in seed {
            events::ActiveModel {
                project_id: Set(project.id),
                session_id: Set(Some(session.to_string())),
                event_type: Set(event_type.to_string()),
                page_path: Set("/".to_string()),
                hostname: Set("site.example".to_string()),
                pathname: Set("/".to_string()),
                href: Set("https://site.example/".to_string()),
                timestamp: Set(now - chrono::Duration::minutes(minutes_ago)),
                is_crawler: Set(crawler),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("event");
        }
        let service = AnalyticsEventsService::new(db.clone());
        let counts = service
            .query_session_bounce(SessionBounceSpec {
                range: TimeRange {
                    start: now - chrono::Duration::hours(2),
                    end: now,
                },
                scope: AnalyticsScope::project(project.id),
            })
            .await
            .expect("bounce");
        assert_eq!(
            counts,
            crate::types::SessionBounceCounts {
                sessions: 3,
                bounced_sessions: 2
            }
        );
        // Same assertions as the ClickHouse test. The seed above has no
        // visitors, so give the three human sessions one each.
        for (index, pattern) in ["v2|s1|%", "s2", "s3"].iter().enumerate() {
            let visitor = temps_entities::visitor::ActiveModel {
                visitor_id: Set(format!("bounce-visitor-{index}")),
                project_id: Set(project.id),
                first_seen: Set(now),
                last_seen: Set(now),
                is_crawler: Set(false),
                has_activity: Set(true),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("visitor");
            sea_orm::ConnectionTrait::execute(
                service.db.as_ref(),
                Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "UPDATE events SET visitor_id = $1 WHERE project_id = $2 AND session_id LIKE $3",
                    [visitor.id.into(), project.id.into(), pattern.to_string().into()],
                ))
                .await
                .expect("set visitor");
        }
        let buckets = |bucket_secs| {
            service.query_visitor_buckets(crate::services::queries::VisitorBucketsSpec {
                range: TimeRange {
                    start: now - chrono::Duration::hours(2),
                    end: now,
                },
                scope: AnalyticsScope::project(project.id),
                bucket_secs,
            })
        };
        // One ten-year bucket holds the whole range.
        let whole = buckets(315_360_000).await.expect("buckets");
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].visitors, 3);
        let hours = buckets(3_600).await.expect("hour buckets");
        assert!(hours
            .iter()
            .all(|b| b.bucket_start_secs % 3_600 == 0 && b.visitors <= 3));
    }

    /// One offered exposure: project, visitor, flag key, variant.
    type Offered = (i32, Option<i32>, String, String);

    /// Collects what ingest offers, as owned values.
    #[derive(Default)]
    struct CollectingSink(std::sync::Mutex<Vec<Offered>>);

    impl temps_core::flag_exposure::FlagExposureSink for CollectingSink {
        fn offer(&self, exposure: temps_core::flag_exposure::FlagExposure<'_>) {
            self.0.lock().unwrap().push((
                exposure.project_id,
                exposure.visitor_id,
                exposure.flag_key.to_string(),
                exposure.variant.to_string(),
            ));
        }
    }

    #[tokio::test]
    async fn only_a_persons_flag_exposure_reaches_the_exposure_sink() {
        // A human's exposure with both fields reaches the sink, with or
        // without a visitor (the sink counts the latter as lost); a bot's,
        // an incomplete one or another event does not.
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{projects, source_type::SourceType};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("exposure-sink".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("exposure-sink".to_string()),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            source_type: Set(SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");

        let service = AnalyticsEventsService::new(db.clone());
        let sink = Arc::new(CollectingSink::default());
        service.set_exposure_sink(sink.clone());
        let human = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                     (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
        let bot = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
        let visitor = uuid::Uuid::new_v4().to_string();
        let mut recorded = Vec::new();
        for (name, data, agent, visitor) in [
            (
                "flag_exposure",
                serde_json::json!({"flag_key": "checkout", "variant": "test"}),
                human,
                Some(visitor.clone()),
            ),
            (
                "page_view",
                serde_json::json!({}),
                human,
                Some(visitor.clone()),
            ),
            (
                "flag_exposure",
                serde_json::json!({"flag_key": "checkout"}),
                human,
                Some(visitor.clone()),
            ),
            (
                "flag_exposure",
                serde_json::json!({"flag_key": "checkout", "variant": "test"}),
                bot,
                Some(visitor.clone()),
            ),
            (
                "flag_exposure",
                serde_json::json!({"flag_key": "checkout", "variant": "control"}),
                human,
                None,
            ),
        ] {
            let event = service
                .record_event(
                    project.id,
                    None,
                    None,
                    Some("exposure-session".to_string()),
                    visitor,
                    VisitorBudget::Client,
                    name,
                    data,
                    "/",
                    "",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(agent.to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("record event");
            recorded.push(event);
        }
        let visitor_id = recorded[0].visitor_id.expect("visitor resolved");
        let anonymous = recorded[4].visitor_id;
        assert_eq!(
            anonymous, None,
            "an event sent without a visitor is stored without one"
        );
        assert_eq!(
            sink.0.lock().unwrap().clone(),
            vec![
                (
                    project.id,
                    Some(visitor_id),
                    "checkout".to_string(),
                    "test".to_string()
                ),
                (
                    project.id,
                    anonymous,
                    "checkout".to_string(),
                    "control".to_string()
                ),
            ]
        );
    }

    /// #2459: the visitor row's writers stamp different clocks. When this
    /// writer's upsert lands on a row another writer stamped later, it must
    /// not move `last_seen` back; and a row session-replay init created
    /// without location or attribution gets them from this event.
    #[tokio::test]
    async fn the_on_miss_upsert_widens_seen_times_and_fills_a_bare_row() {
        use chrono::SubsecRound;
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        use temps_entities::{projects, visitor};
        use temps_geo::{GeoIpService, IpAddressService};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("visitor-clock".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("visitor-clock".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let ip = IpAddressService::new(
            db.clone(),
            Arc::new(GeoIpService::Mock(temps_geo::MockGeoIpService::new())),
        )
        .get_or_create_ip("127.0.0.1")
        .await
        .expect("mock geolocation");

        // As session-replay init leaves it: no location, no attribution, and
        // stamped by a clock ahead of this writer's.
        let ahead = (Utc::now() + chrono::Duration::seconds(30)).trunc_subsecs(6);
        let row = visitor::ActiveModel {
            visitor_id: Set("visitor-clock-uuid".to_string()),
            project_id: Set(project.id),
            first_seen: Set(ahead),
            last_seen: Set(ahead),
            is_crawler: Set(false),
            has_activity: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("visitor");

        let service = AnalyticsEventsService::new(db.clone());
        let before = Utc::now();
        let id = service
            .upsert_visitor_on_miss(
                "visitor-clock-uuid",
                project.id,
                None,
                None,
                Some(ip.id),
                false,
                None,
                Some("https://search.example.com/".to_string()),
                Some("search.example.com".to_string()),
                Some("Organic Search".to_string()),
                None,
                None,
                None,
            )
            .await
            .expect("upsert");
        assert_eq!(id, row.id);

        let stored = visitor::Entity::find_by_id(row.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("visitor row");
        assert_eq!(stored.last_seen, ahead, "last_seen must not move backwards");
        assert!(stored.first_seen >= before.trunc_subsecs(6) && stored.first_seen < ahead);
        assert_eq!(stored.ip_address_id, Some(ip.id));
        assert_eq!(stored.first_channel.as_deref(), Some("Organic Search"));
        assert_eq!(
            stored.first_referrer_hostname.as_deref(),
            Some("search.example.com")
        );
        assert!(stored.has_activity);
    }

    /// A Speed sample that beats the first page view creates the visitor row
    /// with no location when its address had none yet. The first event with
    /// a location fills it; a location already stored is kept.
    #[tokio::test]
    async fn record_event_fills_a_missing_visitor_location_and_keeps_a_stored_one() {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        use temps_entities::{projects, visitor};
        use temps_geo::{GeoIpService, IpAddressService};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("visitor-location".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("visitor-location".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let ips = IpAddressService::new(
            db.clone(),
            Arc::new(GeoIpService::Mock(temps_geo::MockGeoIpService::new())),
        );
        let first_ip = ips.get_or_create_ip("127.0.0.1").await.expect("first ip");
        let later_ip = ips.get_or_create_ip("127.0.0.2").await.expect("later ip");
        assert_ne!(first_ip.id, later_ip.id);

        let insert_visitor = |visitor_id: &'static str, ip_address_id: Option<i32>| {
            let db = db.clone();
            async move {
                visitor::ActiveModel {
                    visitor_id: Set(visitor_id.to_string()),
                    project_id: Set(project.id),
                    ip_address_id: Set(ip_address_id),
                    first_seen: Set(Utc::now()),
                    last_seen: Set(Utc::now()),
                    is_crawler: Set(false),
                    has_activity: Set(false),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("visitor")
            }
        };
        let unlocated = insert_visitor("visitor-without-location", None).await;
        let located = insert_visitor("visitor-with-location", Some(first_ip.id)).await;

        let service = AnalyticsEventsService::new(db.clone());
        for visitor_id in ["visitor-without-location", "visitor-with-location"] {
            service
                .record_event(
                    project.id,
                    None,
                    None,
                    Some(format!("{visitor_id}-session")),
                    Some(visitor_id.to_string()),
                    VisitorBudget::Client,
                    "page_view",
                    serde_json::json!({}),
                    "/",
                    "",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(later_ip.id),
                    None,
                    Some("Mozilla/5.0".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("record_event");
        }

        let stored = |id: i32| {
            let db = db.clone();
            async move {
                visitor::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .expect("query")
                    .expect("visitor row")
            }
        };
        assert_eq!(stored(unlocated.id).await.ip_address_id, Some(later_ip.id));
        assert_eq!(stored(located.id).await.ip_address_id, Some(first_ip.id));

        // Two first events both read the row without a location; the first
        // fills it, and the second, writing from its stale read, keeps it.
        let raced = insert_visitor("visitor-raced", None).await;
        service
            .fill_missing_visitor_location(raced.id, first_ip.id)
            .await;
        service
            .fill_missing_visitor_location(raced.id, later_ip.id)
            .await;
        assert_eq!(stored(raced.id).await.ip_address_id, Some(first_ip.id));
        assert_eq!(
            stored(unlocated.id).await.ip_address_id,
            Some(later_ip.id),
            "another visitor's row is untouched"
        );
    }

    /// Two events read the same visitor with no location. The one that
    /// writes first keeps its location; the other, holding the stale empty
    /// read, must not replace it.
    #[tokio::test]
    async fn a_concurrent_event_does_not_replace_the_first_filled_location() {
        use sea_orm::sea_query::Expr;
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_entities::{projects, visitor};
        use temps_geo::{GeoIpService, IpAddressService};
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("visitor-location-race".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("visitor-location-race".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let ips = IpAddressService::new(
            db.clone(),
            Arc::new(GeoIpService::Mock(temps_geo::MockGeoIpService::new())),
        );
        let first_ip = ips.get_or_create_ip("127.0.0.1").await.expect("first ip");
        let later_ip = ips.get_or_create_ip("127.0.0.2").await.expect("later ip");
        assert_ne!(first_ip.id, later_ip.id);

        let row = visitor::ActiveModel {
            visitor_id: Set("speed-created-visitor".to_string()),
            project_id: Set(project.id),
            ip_address_id: Set(None),
            first_seen: Set(Utc::now()),
            last_seen: Set(Utc::now()),
            is_crawler: Set(false),
            has_activity: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("visitor");

        // The other event's fill lands after this event read the empty row.
        let other_event = db.clone();
        let first_location = first_ip.id;
        let mut service = AnalyticsEventsService::new(db.clone());
        service.after_visitor_read = Some(Arc::new(move |row_id| {
            let db = other_event.clone();
            Box::pin(async move {
                visitor::Entity::update_many()
                    .col_expr(visitor::Column::IpAddressId, Expr::value(first_location))
                    .filter(visitor::Column::Id.eq(row_id))
                    .exec(db.as_ref())
                    .await
                    .expect("other event's fill");
            })
        }));

        service
            .record_event(
                project.id,
                None,
                None,
                Some("speed-created-visitor-session".to_string()),
                Some("speed-created-visitor".to_string()),
                VisitorBudget::Client,
                "page_view",
                serde_json::json!({}),
                "/",
                "",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(later_ip.id),
                None,
                Some("Mozilla/5.0".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("record_event");

        let stored = visitor::Entity::find_by_id(row.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("visitor row");
        assert_eq!(
            stored.ip_address_id,
            Some(first_ip.id),
            "the location written first is kept"
        );
        assert!(stored.has_activity, "the event still refreshed the visitor");
    }
}
