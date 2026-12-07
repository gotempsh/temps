// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the insights API can answer for one project, and why not when it
//! cannot (ADR-126 D1).
//!
//! An agent calls this first, so "not set up yet" (no goals, no revenue
//! integration, cookieless tracking) and "not supported on this storage
//! backend" are told apart from "does not exist" without inferring it from a
//! 404 or a 500.

use std::sync::Arc;

use sea_orm::{DatabaseConnection, FromQueryResult};
use serde::Serialize;
use utoipa::ToSchema;

use temps_core::analytics_series::AnalyticsAlertWiring;

use crate::common::{console, statement, Binds, StorageProfile};
use crate::error::InsightsError;

/// One insight the API can compute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InsightsFeature {
    /// Search persons, read a profile and a timeline, unlink a visitor.
    Persons,
    /// Conversions in a person's timeline and first-touch summary.
    PersonConversions,
    /// Revenue in a person's timeline, linked through the `customer_ref` trait.
    PersonRevenue,
    /// Delete a person and all their analytics data.
    PersonDeletion,
    /// Before and after a deployment, flag change, alarm or instant:
    /// visitors, bounce rate, error rate and p95 latency.
    ChangeImpact,
    /// Conversion in an impact comparison; needs a goal.
    ConversionImpact,
    /// Revenue in an impact comparison; needs a revenue integration.
    RevenueImpact,
    /// Metric alert rules on visitors or conversions per window.
    AnalyticsAlerts,
    /// Why sessions leave a funnel at a step.
    FunnelDropOff,
    /// Request latency of the sessions compared in a drop-off; needs the
    /// request logs in PostgreSQL.
    FunnelDropOffLatency,
    /// Error groups ranked by the visitors, persons and paying customers
    /// they reach.
    ErrorImpact,
    /// Recurring revenue of the paying customers an error reaches; needs a
    /// revenue integration and the `customer_ref` trait.
    ErrorRevenueImpact,
    /// Conversion of fast and slow page loads; needs a goal.
    PageSpeedConversion,
    /// A/B tests on flag variants with results and safety checks; needs a
    /// goal (or a funnel) to measure.
    Experiments,
    /// The p95 latency safety check of an experiment; needs the request
    /// logs in PostgreSQL.
    ExperimentLatencySafety,
    /// AI gateway cost per person, plan and paying customer; needs gateway
    /// requests tagged `user:<user id>`.
    AiCostPerCustomer,
    /// Visitors, conversions and revenue during an alarm, an uptime
    /// incident or a window, against the same hours of earlier weeks.
    IncidentImpact,
    /// Why a metric moved: the window against the one before, with candidate
    /// causes ranked by a deterministic score.
    WhatChanged,
    /// Weekly retention cohorts; needs persistent visitor identity.
    Retention,
    /// Retention split by errors in the first session; needs events in
    /// PostgreSQL, where error events are.
    RetentionErrorSplit,
    /// Named analytics questions kept to run again.
    SavedInsights,
    /// Events, breakdowns and funnels downloaded as CSV.
    CsvExport,
}

/// Whether one feature works for this project now.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct FeatureCapability {
    pub feature: InsightsFeature,
    /// True when the feature answers with data right now.
    pub configured: bool,
    /// True when this installation's storage can compute it at all. False
    /// means a typed "not supported on this backend" error, never wrong data.
    pub supported_on_backend: bool,
    /// Why it is not available, when it is not.
    pub reason: Option<String>,
    /// Where to set it up, when something is missing: a route of the web
    /// console (`/projects/{slug}/...`, `/settings/...`), never an API path.
    pub setup_path: Option<String>,
}

/// What the insights API can answer for a project.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct InsightsCapabilities {
    pub project_id: i32,
    /// Where analytics events are read from: `postgres` or `clickhouse`.
    pub events_backend: String,
    /// Where request logs (latency, status codes) live: `postgres` or `clickhouse`.
    pub request_logs_backend: String,
    /// `persistent` or `cookieless`. Cookieless projects cannot follow a
    /// visitor across days, so retention and person history are limited.
    pub identity_mode: String,
    pub features: Vec<FeatureCapability>,
}

#[derive(Debug, FromQueryResult)]
struct Facts {
    slug: String,
    identity_mode: String,
    has_goals: bool,
    /// An experiment can measure a funnel instead of a goal.
    has_funnels: bool,
    has_revenue_integration: bool,
    has_ai_usage: bool,
}

pub struct CapabilityService {
    db: Arc<DatabaseConnection>,
    storage: StorageProfile,
    /// Set once a metric alert evaluator in this process reads analytics
    /// series; until then analytics alerts are not reported as ready.
    alerts: Arc<AnalyticsAlertWiring>,
}

impl CapabilityService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        storage: StorageProfile,
        alerts: Arc<AnalyticsAlertWiring>,
    ) -> Self {
        Self {
            db,
            storage,
            alerts,
        }
    }

    pub fn storage(&self) -> StorageProfile {
        self.storage
    }

    async fn facts(&self, project_id: i32) -> Result<Facts, InsightsError> {
        let mut b = Binds::default();
        let p = b.push(project_id);
        let sql = format!(
            "SELECT p.slug, p.analytics_identity_mode::text AS identity_mode, \
                 EXISTS (SELECT 1 FROM analytics_goals g WHERE g.project_id = p.id) AS has_goals, \
                 EXISTS (SELECT 1 FROM funnels f WHERE f.project_id = p.id) AS has_funnels, \
                 EXISTS (SELECT 1 FROM revenue_integrations r WHERE r.project_id = p.id) AS has_revenue_integration, \
                 EXISTS (SELECT 1 FROM ai_usage_logs u WHERE u.project_id = p.id \
                         AND u.timestamp > NOW() - INTERVAL '30 days') AS has_ai_usage \
             FROM projects p WHERE p.id = {p} AND NOT p.is_deleted"
        );
        Facts::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "read insight capabilities"))?
            .ok_or(InsightsError::ProjectNotFound { project_id })
    }

    pub async fn for_project(
        &self,
        project_id: i32,
    ) -> Result<InsightsCapabilities, InsightsError> {
        let facts = self.facts(project_id).await?;
        Ok(self.assemble(project_id, facts))
    }

    fn assemble(&self, project_id: i32, facts: Facts) -> InsightsCapabilities {
        let ready = |feature| FeatureCapability {
            feature,
            configured: true,
            supported_on_backend: true,
            reason: None,
            setup_path: None,
        };
        let missing = |feature, reason: String, setup_path: String| FeatureCapability {
            feature,
            configured: false,
            supported_on_backend: true,
            reason: Some(reason),
            setup_path: Some(setup_path),
        };
        let cookieless = facts.identity_mode == "cookieless";
        // A cookieless visitor lasts one day, so a person cannot be
        // followed across visits and an experiment cannot keep a visitor
        // on one variant. The identity mode is the setting that fixes it.
        let cookieless_reason = |what: &str| {
            format!(
                "The project tracks visitors in cookieless mode, where a visitor lasts one day, \
                 so {what}; switch visitor identity to persistent"
            )
        };
        let mut features = vec![if cookieless {
            missing(
                InsightsFeature::Persons,
                cookieless_reason("a person cannot be followed across visits"),
                console::identity(&facts.slug),
            )
        } else {
            ready(InsightsFeature::Persons)
        }];
        features.push(if cookieless {
            missing(
                InsightsFeature::PersonConversions,
                cookieless_reason("a person cannot be followed across visits"),
                console::identity(&facts.slug),
            )
        } else if facts.has_goals {
            ready(InsightsFeature::PersonConversions)
        } else {
            missing(
                InsightsFeature::PersonConversions,
                "The project defines no conversion goals".into(),
                console::goals(&facts.slug),
            )
        });
        features.push(if cookieless {
            missing(
                InsightsFeature::PersonRevenue,
                cookieless_reason("a person cannot be followed across visits"),
                console::identity(&facts.slug),
            )
        } else if facts.has_revenue_integration {
            ready(InsightsFeature::PersonRevenue)
        } else {
            missing(
                InsightsFeature::PersonRevenue,
                "The project has no revenue integration, so there are no revenue events to link"
                    .into(),
                console::revenue(&facts.slug),
            )
        });
        features.push(ready(InsightsFeature::PersonDeletion));
        features.push(ready(InsightsFeature::ChangeImpact));
        features.push(if facts.has_goals {
            ready(InsightsFeature::ConversionImpact)
        } else {
            missing(
                InsightsFeature::ConversionImpact,
                "The project defines no conversion goals".into(),
                console::goals(&facts.slug),
            )
        });
        features.push(if facts.has_revenue_integration {
            ready(InsightsFeature::RevenueImpact)
        } else {
            missing(
                InsightsFeature::RevenueImpact,
                "The project has no revenue integration, so there are no payments to compare"
                    .into(),
                console::revenue(&facts.slug),
            )
        });
        features.push(if self.alerts.is_wired() {
            ready(InsightsFeature::AnalyticsAlerts)
        } else {
            FeatureCapability {
                feature: InsightsFeature::AnalyticsAlerts,
                configured: false,
                supported_on_backend: true,
                reason: Some(
                    "No metric alert evaluator reads analytics series in this server process, so \
                     an analytics alert rule would be saved but never evaluated"
                        .into(),
                ),
                setup_path: None,
            }
        });
        features.push(ready(InsightsFeature::FunnelDropOff));
        features.push(if self.storage.request_logs_in_clickhouse {
            FeatureCapability {
                feature: InsightsFeature::FunnelDropOffLatency,
                configured: false,
                supported_on_backend: false,
                reason: Some(
                    "Request logs are stored in ClickHouse; latency per funnel session is only \
                     computed from PostgreSQL request logs"
                        .into(),
                ),
                setup_path: None,
            }
        } else {
            ready(InsightsFeature::FunnelDropOffLatency)
        });
        features.push(ready(InsightsFeature::ErrorImpact));
        features.push(if facts.has_revenue_integration {
            ready(InsightsFeature::ErrorRevenueImpact)
        } else {
            missing(
                InsightsFeature::ErrorRevenueImpact,
                "The project has no revenue integration, so no subscription can be matched to \
                 the people an error reaches"
                    .into(),
                console::revenue(&facts.slug),
            )
        });
        features.push(if facts.has_goals {
            ready(InsightsFeature::PageSpeedConversion)
        } else {
            missing(
                InsightsFeature::PageSpeedConversion,
                "The project defines no conversion goals".into(),
                console::goals(&facts.slug),
            )
        });
        features.push(if cookieless {
            missing(
                InsightsFeature::Experiments,
                cookieless_reason("a returning visitor cannot be kept on the variant they saw"),
                console::identity(&facts.slug),
            )
        } else if facts.has_goals || facts.has_funnels {
            ready(InsightsFeature::Experiments)
        } else {
            missing(
                InsightsFeature::Experiments,
                "The project defines no conversion goal or funnel for an experiment to measure"
                    .into(),
                console::goals(&facts.slug),
            )
        });
        features.push(if self.storage.request_logs_in_clickhouse {
            FeatureCapability {
                feature: InsightsFeature::ExperimentLatencySafety,
                configured: false,
                supported_on_backend: false,
                reason: Some(
                    "Request logs are stored in ClickHouse; latency per exposed visitor is only \
                     computed from PostgreSQL request logs"
                        .into(),
                ),
                setup_path: None,
            }
        } else {
            ready(InsightsFeature::ExperimentLatencySafety)
        });
        features.push(ready(InsightsFeature::IncidentImpact));
        features.push(ready(InsightsFeature::WhatChanged));
        features.push(ready(InsightsFeature::SavedInsights));
        features.push(ready(InsightsFeature::CsvExport));
        features.push(if cookieless {
            missing(
                InsightsFeature::Retention,
                "The project tracks visitors in cookieless mode, where a visitor lasts one day, \
                 so nobody can be followed across weeks"
                    .into(),
                console::identity(&facts.slug),
            )
        } else {
            ready(InsightsFeature::Retention)
        });
        features.push(if self.storage.events_in_clickhouse {
            FeatureCapability {
                feature: InsightsFeature::RetentionErrorSplit,
                configured: false,
                supported_on_backend: false,
                reason: Some(
                    "Events are read from ClickHouse and error events live in PostgreSQL, so \
                     retention cannot be split by errors in the first session"
                        .into(),
                ),
                setup_path: None,
            }
        } else {
            ready(InsightsFeature::RetentionErrorSplit)
        });
        features.push(if facts.has_ai_usage {
            ready(InsightsFeature::AiCostPerCustomer)
        } else {
            missing(
                InsightsFeature::AiCostPerCustomer,
                "The project made no AI gateway request in the last 30 days; tag each request \
                 'user:<user id>' (header x-tags) to attribute its cost to a person"
                    .into(),
                console::AI_PROVIDERS.into(),
            )
        });
        let backend = |in_clickhouse: bool| {
            if in_clickhouse {
                "clickhouse"
            } else {
                "postgres"
            }
        };
        InsightsCapabilities {
            project_id,
            events_backend: backend(self.storage.events_in_clickhouse).into(),
            request_logs_backend: backend(self.storage.request_logs_in_clickhouse).into(),
            identity_mode: facts.identity_mode,
            features,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;

    fn facts_row(goals: bool, revenue: bool) -> BTreeMap<String, sea_orm::Value> {
        BTreeMap::from([
            ("slug".to_string(), "shop".into()),
            ("identity_mode".to_string(), "persistent".into()),
            ("has_goals".to_string(), goals.into()),
            ("has_funnels".to_string(), false.into()),
            ("has_revenue_integration".to_string(), revenue.into()),
            ("has_ai_usage".to_string(), (goals && revenue).into()),
        ])
    }

    fn service(db: MockDatabase, storage: StorageProfile) -> CapabilityService {
        let alerts = Arc::new(AnalyticsAlertWiring::new());
        alerts.mark_wired();
        CapabilityService::new(Arc::new(db.into_connection()), storage, alerts)
    }

    #[tokio::test]
    async fn missing_setup_is_reported_with_where_to_fix_it() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![facts_row(false, false)]]);
        let caps = service(db, StorageProfile::postgres_only())
            .for_project(7)
            .await
            .unwrap();
        let conversions = caps
            .features
            .iter()
            .find(|f| f.feature == InsightsFeature::PersonConversions)
            .unwrap();
        assert!(!conversions.configured);
        assert_eq!(
            conversions.setup_path.as_deref(),
            Some("/projects/shop/analytics/conversions")
        );
        let revenue = caps
            .features
            .iter()
            .find(|f| f.feature == InsightsFeature::PersonRevenue)
            .unwrap();
        assert!(!revenue.configured);
        assert!(revenue
            .reason
            .as_deref()
            .unwrap()
            .contains("revenue integration"));
        assert_eq!(caps.events_backend, "postgres");

        // Impact on errors and latency needs nothing; conversion and revenue
        // impact need what the person features need.
        let find = |feature| caps.features.iter().find(|f| f.feature == feature).unwrap();
        assert!(find(InsightsFeature::ChangeImpact).configured);
        assert!(find(InsightsFeature::AnalyticsAlerts).configured);
        assert!(find(InsightsFeature::ErrorImpact).configured);
        assert_eq!(
            find(InsightsFeature::ErrorRevenueImpact)
                .setup_path
                .as_deref(),
            Some("/projects/shop/revenue")
        );
        assert_eq!(
            find(InsightsFeature::PageSpeedConversion)
                .setup_path
                .as_deref(),
            Some("/projects/shop/analytics/conversions")
        );
        assert_eq!(
            find(InsightsFeature::ConversionImpact)
                .setup_path
                .as_deref(),
            Some("/projects/shop/analytics/conversions")
        );
        assert_eq!(
            find(InsightsFeature::RevenueImpact).setup_path.as_deref(),
            Some("/projects/shop/revenue")
        );
        let ai_cost = find(InsightsFeature::AiCostPerCustomer);
        assert_eq!(
            ai_cost.setup_path.as_deref(),
            Some("/settings/ai-providers")
        );
        // Every setup link is a console route addressed by slug, never an
        // API path that 404s in the console.
        for feature in &caps.features {
            if let Some(path) = feature.setup_path.as_deref() {
                assert!(
                    path.starts_with("/projects/shop/") || path.starts_with("/settings/"),
                    "{feature:?}"
                );
            }
        }
        assert!(ai_cost
            .reason
            .as_deref()
            .unwrap()
            .contains("user:<user id>"));
    }

    #[tokio::test]
    async fn configured_features_carry_no_reason() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![facts_row(true, true)]]);
        let caps = service(db, StorageProfile::clickhouse())
            .for_project(7)
            .await
            .unwrap();
        // Everything is set up; only drop-off latency needs PostgreSQL
        // request logs, and says so instead of reading as unconfigured.
        for feature in &caps.features {
            if matches!(
                feature.feature,
                InsightsFeature::FunnelDropOffLatency
                    | InsightsFeature::ExperimentLatencySafety
                    | InsightsFeature::RetentionErrorSplit
            ) {
                assert!(!feature.configured && !feature.supported_on_backend);
                assert!(feature.reason.as_deref().unwrap().contains("ClickHouse"));
            } else {
                assert!(
                    feature.configured && feature.reason.is_none(),
                    "{feature:?}"
                );
            }
        }
        assert_eq!(caps.request_logs_backend, "clickhouse");
    }

    /// An experiment can measure a funnel, so a project with funnels and
    /// no goals can run one.
    #[tokio::test]
    async fn a_funnel_is_enough_for_an_experiment() {
        let mut row = facts_row(false, false);
        row.insert("has_funnels".to_string(), true.into());
        let db = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row]]);
        let caps = service(db, StorageProfile::postgres_only())
            .for_project(7)
            .await
            .unwrap();
        let feature = |f: InsightsFeature| caps.features.iter().find(|c| c.feature == f).unwrap();
        assert!(feature(InsightsFeature::Experiments).configured);
        assert!(
            !feature(InsightsFeature::PersonConversions).configured,
            "goals are still missing elsewhere"
        );
    }

    #[tokio::test]
    async fn analytics_alerts_are_not_ready_until_an_evaluator_reads_them() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![facts_row(true, true)]]);
        let caps = CapabilityService::new(
            Arc::new(db.into_connection()),
            StorageProfile::postgres_only(),
            Arc::new(AnalyticsAlertWiring::new()),
        )
        .for_project(7)
        .await
        .unwrap();
        let alerts = caps
            .features
            .iter()
            .find(|f| f.feature == InsightsFeature::AnalyticsAlerts)
            .unwrap();
        assert!(!alerts.configured);
        assert!(alerts
            .reason
            .as_deref()
            .unwrap()
            .contains("never evaluated"));
    }

    #[tokio::test]
    async fn a_cookieless_project_has_no_persons_or_experiments() {
        let mut row = facts_row(true, true);
        row.insert("identity_mode".to_string(), "cookieless".into());
        let db = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row]]);
        let caps = service(db, StorageProfile::postgres_only())
            .for_project(7)
            .await
            .unwrap();
        for feature in [
            InsightsFeature::Persons,
            InsightsFeature::PersonConversions,
            InsightsFeature::PersonRevenue,
            InsightsFeature::Experiments,
            InsightsFeature::Retention,
        ] {
            let found = caps.features.iter().find(|f| f.feature == feature).unwrap();
            assert!(!found.configured, "{feature:?}");
            assert!(
                found.reason.as_deref().unwrap().contains("cookieless"),
                "{feature:?}"
            );
            assert_eq!(
                found.setup_path.as_deref(),
                Some("/projects/shop/analytics/settings#visitor-identity"),
                "{feature:?}"
            );
        }
        // Deleting a person's data is never gated on the identity mode.
        assert!(
            caps.features
                .iter()
                .find(|f| f.feature == InsightsFeature::PersonDeletion)
                .unwrap()
                .configured
        );
    }

    #[tokio::test]
    async fn an_unknown_project_is_not_found_with_its_id() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let error = service(db, StorageProfile::postgres_only())
            .for_project(404)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Project 404 not found");
    }

    #[tokio::test]
    async fn a_database_failure_names_the_operation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())]);
        let error = service(db, StorageProfile::postgres_only())
            .for_project(7)
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("read insight capabilities for project 7"));
    }
}
