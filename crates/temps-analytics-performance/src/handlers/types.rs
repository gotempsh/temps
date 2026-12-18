// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::services::service::PerformanceService;
use std::sync::Arc;
use temps_analytics::ingest_keys::{AnalyticsIngestKeyService, AnalyticsIngestRateLimiter};

#[derive(Clone)]
pub struct AppState {
    pub performance_service: Arc<PerformanceService>,
    pub route_table: Arc<temps_routes::CachedPeerTable>,
    pub ip_address_service: Arc<temps_geo::IpAddressService>,
    /// Optional checker for team-based project access (human sessions only).
    /// `None` in plain OSS (no-op); registered by EE Teams when installed.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// ADR-040: resolves an `X-Temps-Analytics-Key` / `?temps_key=` credential
    /// to a project scope for apps Temps does not deploy, where the route table
    /// has no entry to match `Host` against.
    pub ingest_key_service: Arc<AnalyticsIngestKeyService>,
    /// Per-key sliding-window limiter for the keyed ingest path.
    pub ingest_rate_limiter: Arc<AnalyticsIngestRateLimiter>,
    /// The project's traffic filters (IP, network, country), so a visitor the
    /// project excluded does not reach the Speed reports either.
    pub traffic_filters: Arc<temps_analytics_events::traffic_settings::TrafficFilterService>,
    /// The project's analytics settings, for the referrer-spam choice.
    pub traffic_settings:
        Arc<temps_analytics_events::traffic_settings::ProjectAnalyticsSettingsService>,
    /// Page views event ingest excluded by their referrer, which samples from
    /// SDKs that send no referrer follow.
    pub referrer_excluded_page_views:
        Arc<temps_analytics_events::traffic_settings::ReferrerExcludedPageViews>,
    /// A cookieless project's visitor and session, derived from the request
    /// as event ingest derives them (ADR 109 D3).
    pub cookieless_identity: Arc<temps_analytics::cookieless::CookielessIdentity>,
}
