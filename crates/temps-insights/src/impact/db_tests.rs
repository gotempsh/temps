// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Impact and the alert series against a migrated PostgreSQL: the queries
//! are raw SQL, so only a real database proves they run.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, DurationRound, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_analytics_events::services::AnalyticsEventsService;
use temps_analytics_funnels::goals::{AnalyticsGoalInput, AnalyticsGoalKind, AnalyticsGoalService};
use temps_core::analytics_series::{
    AnalyticsSeriesKind, AnalyticsSeriesScope, AnalyticsSeriesSource,
};
use temps_entities::{deployments, revenue_events, revenue_integrations};

use super::series::AnalyticsSeriesProvider;
use super::service::{ImpactService, RequestTraffic, RequestWindow};
use super::types::*;
use crate::persons::db_tests::{create_event, create_project, create_visitor, test_db};

/// 1% errors before `pivot`, 5% after, 10,000 requests per window.
struct PivotTraffic {
    pivot: DateTime<Utc>,
}

#[async_trait]
impl RequestTraffic for PivotTraffic {
    async fn window(
        &self,
        _project_id: i32,
        _start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<RequestWindow, String> {
        Ok(RequestWindow {
            requests: 10_000,
            errors: if end <= self.pivot { 100 } else { 500 },
            p95_ms: Some(100.0),
        })
    }
}

async fn create_deployment(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    ready_at: DateTime<Utc>,
    message: &str,
) -> i32 {
    deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set(format!("d-{}", ready_at.timestamp())),
        state: Set("completed".to_string()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        ready_at: Set(Some(ready_at)),
        created_at: Set(ready_at - Duration::minutes(5)),
        updated_at: Set(ready_at),
        commit_sha: Set(Some("0123456789abcdef".to_string())),
        commit_message: Set(Some(message.to_string())),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("deployment")
    .id
}

/// Revenue around a deployment sums payments only: an invoice and its
/// derived MRR row repeat a payment, and a refund is stored with a positive
/// amount. The main currency is the one most payments were made in.
#[tokio::test]
async fn deployment_revenue_counts_each_payment_once() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "impact-revenue").await;
    let now = Utc::now();
    let ready_at = now - Duration::hours(30);
    create_deployment(
        db.as_ref(),
        project_id,
        environment_id,
        ready_at,
        "feat: pricing",
    )
    .await;
    let integration = revenue_integrations::ActiveModel {
        project_id: Set(project_id),
        provider: Set("stripe".into()),
        webhook_path_token: Set("token-impact".into()),
        webhook_signing_secret_encrypted: Set("sealed".into()),
        status: Set("active".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("integration")
    .id;
    let mut n = 0;
    let mut event = |event_type: &'static str, amount: i64, currency: &'static str| {
        n += 1;
        revenue_events::ActiveModel {
            project_id: Set(project_id),
            integration_id: Set(integration),
            provider: Set("stripe".into()),
            provider_event_id: Set(format!("evt_{n}")),
            event_type: Set(event_type.into()),
            amount_minor: Set(Some(amount)),
            currency: Set(Some(currency.into())),
            occurred_at: Set(ready_at + Duration::hours(2)),
            payload: Set(serde_json::json!({})),
            created_at: Set(now),
            ..Default::default()
        }
    };
    let rows = vec![
        // One payment in USD, with its invoice, its MRR row and a refund.
        event("charge.succeeded", 1_200, "usd"),
        event("invoice.paid", 1_200, "usd"),
        event("mrr.realized", 1_200, "usd"),
        event("charge.refunded", 600, "usd"),
        // More rows in EUR, none of them a payment.
        event("invoice.paid", 900, "eur"),
        event("mrr.realized", 900, "eur"),
        event("invoice.paid", 900, "eur"),
        event("mrr.realized", 900, "eur"),
        event("charge.refunded", 900, "eur"),
    ];
    for row in rows {
        row.insert(db.as_ref()).await.expect("revenue event");
    }

    let impact = ImpactService::new(
        db.clone(),
        Arc::new(AnalyticsGoalService::new(db.clone())),
        Arc::new(AnalyticsEventsService::new(db.clone())),
        Arc::new(PivotTraffic { pivot: ready_at }),
    );
    let list = impact
        .list_deployment_impacts(
            project_id,
            &DeploymentImpactListQuery {
                metric: Some(ImpactMetric::Revenue),
                goal_id: None,
                environment_id: None,
                window_hours: Some(24),
                page: None,
                page_size: None,
            },
            now,
        )
        .await
        .expect("list");
    let deployment = &list.deployments[0];
    let comparison = deployment
        .comparison
        .as_ref()
        .unwrap_or_else(|| panic!("revenue is measurable: {:?}", deployment.unavailable_reason));
    assert!(
        comparison
            .currency
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("usd")),
        "{:?}",
        comparison.currency
    );
    assert_eq!(comparison.after.sample_size, 1, "one payment");
    assert_eq!(comparison.after.value, Some(1_200.0 / 24.0));
}

#[tokio::test]
async fn deployments_are_listed_newest_first_with_their_impact() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "impact-list").await;
    let now = Utc::now();
    let older = create_deployment(
        db.as_ref(),
        project_id,
        environment_id,
        now - Duration::hours(72),
        "fix: older",
    )
    .await;
    let newer = create_deployment(
        db.as_ref(),
        project_id,
        environment_id,
        now - Duration::hours(30),
        "feat: newer\n\nwith a body",
    )
    .await;
    // Never became ready: left out.
    deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set("failed".to_string()),
        state: Set("failed".to_string()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("failed deployment");

    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let impact = ImpactService::new(
        db.clone(),
        goals,
        Arc::new(AnalyticsEventsService::new(db.clone())),
        Arc::new(PivotTraffic {
            pivot: now - Duration::hours(30),
        }),
    );
    let list = impact
        .list_deployment_impacts(
            project_id,
            &DeploymentImpactListQuery {
                metric: None,
                goal_id: None,
                environment_id: None,
                window_hours: Some(24),
                page: None,
                page_size: None,
            },
            now,
        )
        .await
        .expect("list");
    assert_eq!(list.total, 2);
    assert_eq!(
        list.deployments
            .iter()
            .map(|d| d.deployment_id)
            .collect::<Vec<_>>(),
        vec![newer, older]
    );
    let newest = &list.deployments[0];
    assert_eq!(newest.commit_message.as_deref(), Some("feat: newer"));
    let comparison = newest
        .comparison
        .as_ref()
        .expect("error rate is measurable");
    assert_eq!(comparison.metric, ImpactMetric::ErrorRate);
    assert_eq!(comparison.verdict, ImpactVerdict::Regressed);
    assert_eq!(
        newest.api_path,
        format!("/projects/{project_id}/insights/deployments/{newer}/impact")
    );

    // A metric the project cannot answer is explained, not an error.
    let list = impact
        .list_deployment_impacts(
            project_id,
            &DeploymentImpactListQuery {
                metric: Some(ImpactMetric::Conversion),
                goal_id: None,
                environment_id: Some(environment_id),
                window_hours: None,
                page: Some(1),
                page_size: Some(1),
            },
            now,
        )
        .await
        .expect("list");
    assert_eq!(
        (list.total, list.total_pages, list.deployments.len()),
        (2, 2, 1)
    );
    assert!(list.deployments[0].comparison.is_none());
    assert_eq!(
        list.deployments[0].unavailable_reason.as_deref(),
        Some("The project defines no conversion goals")
    );
}

#[tokio::test]
async fn the_alert_series_counts_visitors_and_conversions_per_window() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "impact-series").await;
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let goal = goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: "Signup".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("signup".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: None,
                revenue_currency: None,
            },
        )
        .await
        .expect("goal");

    // Three visitors view a page an hour ago; two of them sign up.
    for (index, signs_up) in [(0, true), (1, true), (2, false)] {
        let visitor = create_visitor(
            db.as_ref(),
            project_id,
            environment_id,
            &format!("v{index}"),
            None,
            None,
            1,
        )
        .await;
        create_event(
            db.as_ref(),
            project_id,
            environment_id,
            visitor,
            "page_view",
            None,
            "/",
            "Firefox",
            1,
        )
        .await;
        if signs_up {
            create_event(
                db.as_ref(),
                project_id,
                environment_id,
                visitor,
                "custom",
                Some("signup"),
                "/",
                "Firefox",
                1,
            )
            .await;
        }
    }

    // A staging environment of the same project: one visitor who signs up.
    let staging = temps_entities::environments::ActiveModel {
        project_id: Set(project_id),
        name: Set("staging".to_string()),
        slug: Set("alert-series-staging".to_string()),
        subdomain: Set("alert-series-staging.temps.localhost".to_string()),
        host: Set("localhost".to_string()),
        upstreams: Set(Default::default()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("staging")
    .id;
    let tester = create_visitor(db.as_ref(), project_id, staging, "tester", None, None, 1).await;
    for (kind, name) in [("page_view", None), ("custom", Some("signup"))] {
        create_event(
            db.as_ref(),
            project_id,
            staging,
            tester,
            kind,
            name,
            "/",
            "Firefox",
            1,
        )
        .await;
    }

    let series = AnalyticsSeriesProvider::new(
        db.clone(),
        goals,
        Arc::new(AnalyticsEventsService::new(db.clone())),
    );
    let now = Utc::now();
    let start = now - Duration::hours(3);
    // The whole project counts both environments; each environment only its own.
    for (environment, visitors, conversions) in [
        (None, 4.0, 3.0),
        (Some(environment_id), 3.0, 2.0),
        (Some(staging), 1.0, 1.0),
    ] {
        let counted = series
            .value(
                AnalyticsSeriesScope::project(project_id).with_environment(environment),
                AnalyticsSeriesKind::Visitors,
                None,
                start,
                now,
            )
            .await
            .expect("visitors");
        assert_eq!(counted, visitors, "visitors in {environment:?}");
        let counted = series
            .value(
                AnalyticsSeriesScope::project(project_id).with_environment(environment),
                AnalyticsSeriesKind::Conversions,
                Some(goal.id),
                start,
                now,
            )
            .await
            .expect("conversions");
        assert_eq!(counted, conversions, "conversions in {environment:?}");
    }
    let visitors = series
        .value(
            AnalyticsSeriesScope::project(project_id).with_environment(Some(environment_id)),
            AnalyticsSeriesKind::Visitors,
            None,
            start,
            now,
        )
        .await
        .expect("visitors");
    assert_eq!(visitors, 3.0);
    let conversions = series
        .value(
            AnalyticsSeriesScope::project(project_id).with_environment(Some(environment_id)),
            AnalyticsSeriesKind::Conversions,
            Some(goal.id),
            start,
            now,
        )
        .await
        .expect("conversions");
    assert_eq!(conversions, 2.0);

    // A goal of another project is not found, never counted.
    let error = series
        .value(
            AnalyticsSeriesScope::project(project_id + 1).with_environment(Some(environment_id)),
            AnalyticsSeriesKind::Conversions,
            Some(goal.id),
            start,
            now,
        )
        .await
        .expect_err("foreign goal");
    assert!(error.to_string().contains(&goal.id.to_string()), "{error}");

    // Whole day buckets over the last ten days: the conversions land in one.
    let end = now.duration_trunc(Duration::days(1)).expect("trunc") + Duration::days(1);
    let buckets = series
        .buckets(
            AnalyticsSeriesScope::project(project_id).with_environment(Some(environment_id)),
            AnalyticsSeriesKind::Conversions,
            Some(goal.id),
            end - Duration::days(10),
            end,
            86_400,
        )
        .await
        .expect("buckets");
    assert_eq!(buckets.len(), 10);
    assert_eq!(buckets.iter().map(|(_, v)| *v).sum::<f64>(), 2.0);
    let visitor_buckets = series
        .buckets(
            AnalyticsSeriesScope::project(project_id).with_environment(Some(environment_id)),
            AnalyticsSeriesKind::Visitors,
            None,
            end - Duration::days(10),
            end,
            86_400,
        )
        .await
        .expect("visitor buckets");
    assert_eq!(visitor_buckets.iter().map(|(_, v)| *v).sum::<f64>(), 3.0);

    // A goal that also tracks revenue counts the same conversions, in the
    // alert series and in deploy and incident impact.
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let paid = goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: "Paid signup".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("signup".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: Some("amount".into()),
                revenue_currency: Some("EUR".into()),
            },
        )
        .await
        .expect("revenue goal");
    let counted = series
        .value(
            AnalyticsSeriesScope::project(project_id).with_environment(Some(environment_id)),
            AnalyticsSeriesKind::Conversions,
            Some(paid.id),
            start,
            now,
        )
        .await
        .expect("conversions on a revenue goal");
    assert_eq!(counted, 2.0);
    let impact = ImpactService::new(
        db.clone(),
        goals,
        Arc::new(AnalyticsEventsService::new(db.clone())),
        Arc::new(PivotTraffic { pivot: now }),
    );
    let row = impact
        .conversion(project_id, &paid, (start, now))
        .await
        .expect("conversion impact on a revenue goal");
    assert_eq!((row.visitors, row.converted), (4, 3));
}

/// A site with a daily rhythm: 8 visitors an hour at night (00:00 to 08:00
/// UTC) and 30 by day, each day up to 10% off, for the seven days before
/// `anchor`. Every visitor views one page once.
async fn seed_daily_traffic(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    anchor: DateTime<Utc>,
) {
    use sea_orm::ConnectionTrait;
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE projects SET created_at = $2 WHERE id = $1",
        [project_id.into(), (anchor - Duration::days(30)).into()],
    ))
    .await
    .expect("backdate the project");
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "WITH hours AS ( \
             SELECT g AS hour_start, extract(hour FROM g)::int AS h, \
                    (extract(epoch FROM g)::bigint / 86400) AS d \
             FROM generate_series($3::timestamptz - interval '7 days', $3::timestamptz - interval '1 hour', interval '1 hour') g \
         ), slots AS ( \
             SELECT hour_start, n FROM hours, \
                    generate_series(1, round((CASE WHEN h < 8 THEN 8 ELSE 30 END) \
                                             * (1.0 + 0.05 * ((d * 7) % 5 - 2)))::int) n \
         ), visitors AS ( \
             INSERT INTO visitor (visitor_id, project_id, environment_id, first_seen, last_seen, is_crawler, has_activity) \
             SELECT 'v-' || extract(epoch FROM hour_start)::bigint || '-' || n, $1, $2, \
                    hour_start + (n % 60) * interval '1 minute', hour_start + (n % 60) * interval '1 minute', false, true \
             FROM slots RETURNING id, first_seen \
         ) \
         INSERT INTO events (project_id, environment_id, visitor_id, session_id, event_type, pathname, page_path, \
                             hostname, href, timestamp, is_crawler, is_entry, is_exit, is_bounce) \
         SELECT $1, $2, id, 's-' || id, 'page_view', '/', '/', 'site.example', 'https://site.example/', \
                first_seen, false, true, true, true FROM visitors",
        [project_id.into(), environment_id.into(), anchor.into()],
    ))
    .await
    .expect("seed daily traffic");
}

/// 05:00 UTC today, or yesterday when it is not 05:00 yet.
fn early_morning() -> DateTime<Utc> {
    let today = Utc::now().duration_trunc(Duration::days(1)).expect("day");
    let anchor = today + Duration::hours(5);
    if anchor > Utc::now() {
        anchor - Duration::days(1)
    } else {
        anchor
    }
}

async fn visitor_impact(slug: &str, extra_after: i64) -> Option<ImpactComparison> {
    let test_db = test_db().await?;
    let db = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), slug).await;
    let anchor = early_morning();
    seed_daily_traffic(db.as_ref(), project_id, environment_id, anchor).await;
    for n in 0..extra_after {
        let key = format!("extra-{n}");
        let visitor =
            create_visitor(db.as_ref(), project_id, environment_id, &key, None, None, 0).await;
        // Inserted at its time: `events` is a hypertable, and an update
        // cannot move a row into another chunk.
        sea_orm::ConnectionTrait::execute(
            db.as_ref(),
            sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO events (project_id, environment_id, visitor_id, session_id, event_type, pathname, \
                                     page_path, hostname, href, timestamp, is_crawler, is_entry, is_exit, is_bounce) \
                 VALUES ($1, $2, $3, 's-' || $3::text, 'page_view', '/', '/', 'site.example', \
                         'https://site.example/', $4, false, true, true, true)",
                [
                    project_id.into(),
                    environment_id.into(),
                    visitor.into(),
                    (anchor - Duration::minutes(5 + 7 * n)).into(),
                ],
            ),
        )
        .await
        .expect("an event in the after window");
    }
    // Deployed at midnight; five hours later, at night all along.
    let deployment = create_deployment(
        db.as_ref(),
        project_id,
        environment_id,
        anchor - Duration::hours(5),
        "chore: nothing visible",
    )
    .await;
    let impact = ImpactService::new(
        db.clone(),
        Arc::new(AnalyticsGoalService::new(db.clone())),
        Arc::new(AnalyticsEventsService::new(db.clone())),
        Arc::new(PivotTraffic { pivot: anchor }),
    );
    let change = impact
        .deployment(project_id, deployment)
        .await
        .expect("deployment");
    let response = impact
        .compare(
            project_id,
            change,
            &[ImpactMetric::Visitors],
            None,
            24,
            anchor,
        )
        .await
        .expect("compare");
    assert!(
        response.unavailable.is_empty(),
        "{:?}",
        response.unavailable
    );
    response.comparisons.into_iter().next()
}

#[tokio::test]
async fn a_recent_deploy_at_night_is_not_a_drop_in_visitors() {
    let Some(c) = visitor_impact("impact-night", 0).await else {
        return;
    };
    assert_eq!(c.verdict, ImpactVerdict::NoSignificantChange, "{c:?}");
    assert_eq!(c.baseline.len(), 5);
    assert_eq!(
        c.interval.as_ref().map(|i| i.method.as_str()),
        Some("seasonal_baseline")
    );
    // Night hours against night hours: about 8 an hour on both sides.
    let before = c.before.value.expect("before");
    let after = c.after.value.expect("after");
    assert!(
        (6.0..10.0).contains(&before) && (6.0..10.0).contains(&after),
        "{c:?}"
    );
}

#[tokio::test]
async fn a_real_step_change_in_visitors_is_still_detected() {
    // 40 more visitors in the five hours after the deploy: double the usual.
    let Some(c) = visitor_impact("impact-step", 40).await else {
        return;
    };
    assert_eq!(c.verdict, ImpactVerdict::Improved, "{c:?}");
    assert!(c.interval.as_ref().is_some_and(|i| i.lower > 0.0));
}
