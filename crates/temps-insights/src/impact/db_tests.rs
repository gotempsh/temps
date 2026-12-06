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
use temps_core::analytics_series::{AnalyticsSeriesKind, AnalyticsSeriesSource};
use temps_entities::deployments;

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

    let series = AnalyticsSeriesProvider::new(
        db.clone(),
        goals,
        Arc::new(AnalyticsEventsService::new(db.clone())),
    );
    let now = Utc::now();
    let start = now - Duration::hours(3);
    let visitors = series
        .value(project_id, AnalyticsSeriesKind::Visitors, None, start, now)
        .await
        .expect("visitors");
    assert_eq!(visitors, 3.0);
    let conversions = series
        .value(
            project_id,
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
            project_id + 1,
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
            project_id,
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
            project_id,
            AnalyticsSeriesKind::Visitors,
            None,
            end - Duration::days(10),
            end,
            86_400,
        )
        .await
        .expect("visitor buckets");
    assert_eq!(visitor_buckets.iter().map(|(_, v)| *v).sum::<f64>(), 3.0);
}
