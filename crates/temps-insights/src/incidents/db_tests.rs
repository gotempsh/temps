// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Incident impact against a migrated PostgreSQL: the baseline queries are
//! raw SQL, so only a real database proves they run.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, Set, Statement};
use temps_analytics_events::services::AnalyticsEventsService;
use temps_analytics_funnels::goals::{AnalyticsGoalInput, AnalyticsGoalKind, AnalyticsGoalService};
use temps_entities::{revenue_events, revenue_integrations, status_incidents};

use super::service::IncidentImpactService;
use super::types::*;
use crate::error::InsightsError;
use crate::handlers::test_support::StubTraffic;
use crate::impact::ImpactService;
use crate::persons::db_tests::{create_event, create_project, create_visitor, test_db};

fn service(db: &Arc<DatabaseConnection>) -> IncidentImpactService {
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let impact = Arc::new(ImpactService::new(
        db.clone(),
        goals,
        Arc::new(AnalyticsEventsService::new(db.clone())),
        Arc::new(StubTraffic),
    ));
    IncidentImpactService::new(db.clone(), impact)
}

async fn payment(
    db: &DatabaseConnection,
    project_id: i32,
    integration_id: i32,
    hours_ago: i64,
    n: u32,
) {
    revenue_event(
        db,
        project_id,
        integration_id,
        "charge.succeeded",
        1_000,
        hours_ago,
        n,
    )
    .await;
}

/// A stored revenue row of any type, in USD.
async fn revenue_event(
    db: &DatabaseConnection,
    project_id: i32,
    integration_id: i32,
    event_type: &str,
    amount_minor: i64,
    hours_ago: i64,
    n: u32,
) {
    revenue_events::ActiveModel {
        project_id: Set(project_id),
        integration_id: Set(integration_id),
        provider: Set("stripe".into()),
        provider_event_id: Set(format!("evt_{event_type}_{hours_ago}_{n}")),
        event_type: Set(event_type.into()),
        amount_minor: Set(Some(amount_minor)),
        currency: Set(Some("usd".into())),
        occurred_at: Set(Utc::now() - Duration::hours(hours_ago)),
        payload: Set(serde_json::json!({})),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("payment");
}

fn query(source: IncidentSource, id: Option<i32>) -> IncidentImpactQuery {
    IncidentImpactQuery {
        source,
        id,
        start: None,
        end: None,
        goal_id: None,
    }
}

#[tokio::test]
async fn an_outage_is_measured_against_the_same_hours_of_earlier_weeks() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "incident-impact").await;
    db.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE projects SET created_at = NOW() - INTERVAL '40 days' WHERE id = $1",
        [project_id.into()],
    ))
    .await
    .expect("backdate project");
    AnalyticsGoalService::new(db.clone())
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
    let integration = revenue_integrations::ActiveModel {
        project_id: Set(project_id),
        provider: Set("stripe".into()),
        webhook_path_token: Set("token-incident".into()),
        webhook_signing_secret_encrypted: Set("sealed".into()),
        status: Set("active".into()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("integration")
    .id;

    let mut visitors = Vec::new();
    for i in 0..50 {
        visitors.push(
            create_visitor(
                db.as_ref(),
                project_id,
                env,
                &format!("v-{i}"),
                None,
                None,
                39,
            )
            .await,
        );
    }
    // The incident: two hours ending an hour ago, 10 visitors, no signup,
    // one payment. Week k before: 30 + 5k visitors, 6 signups, 3 payments.
    for visitor in &visitors[..10] {
        create_event(
            db.as_ref(),
            project_id,
            env,
            *visitor,
            "page_view",
            None,
            "/",
            "Firefox",
            2,
        )
        .await;
    }
    payment(db.as_ref(), project_id, integration, 2, 0).await;
    // The same payment as an invoice and its derived MRR row, and a refund
    // stored with a positive amount: none of them is more revenue.
    for (event_type, amount) in [
        ("invoice.paid", 1_000),
        ("mrr.realized", 1_000),
        ("charge.refunded", 500),
    ] {
        revenue_event(
            db.as_ref(),
            project_id,
            integration,
            event_type,
            amount,
            2,
            0,
        )
        .await;
    }
    for k in 1..=4_i64 {
        let hours_ago = 2 + 168 * k;
        for visitor in &visitors[..(30 + 5 * k) as usize] {
            create_event(
                db.as_ref(),
                project_id,
                env,
                *visitor,
                "page_view",
                None,
                "/",
                "Firefox",
                hours_ago,
            )
            .await;
        }
        for visitor in &visitors[..6] {
            create_event(
                db.as_ref(),
                project_id,
                env,
                *visitor,
                "custom",
                Some("signup"),
                "/",
                "Firefox",
                hours_ago,
            )
            .await;
        }
        for n in 0..3 {
            payment(db.as_ref(), project_id, integration, hours_ago, n).await;
        }
    }
    let now = Utc::now();
    let incident = status_incidents::ActiveModel {
        project_id: Set(project_id),
        title: Set("Checkout down".into()),
        severity: Set("major".into()),
        status: Set("resolved".into()),
        started_at: Set(now - Duration::hours(3)),
        resolved_at: Set(Some(now - Duration::hours(1))),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("incident");

    let service = service(&db);
    let response = service
        .impact(
            project_id,
            &query(IncidentSource::UptimeIncident, Some(incident.id)),
            Utc::now(),
        )
        .await
        .expect("impact");
    assert_eq!(response.baseline_weeks, 4);
    assert_eq!(response.window_minutes, 120);
    assert!(!response.incident.ongoing);
    assert_eq!(response.incident.label, "Checkout down");
    assert!(
        response.unavailable.is_empty(),
        "{:?}",
        response.unavailable
    );

    let find = |kind| {
        response
            .metrics
            .iter()
            .find(|m| m.metric == kind)
            .expect("metric")
    };
    let visitors = find(IncidentMetricKind::Visitors);
    assert_eq!(visitors.during, 10.0);
    assert_eq!(
        visitors
            .baseline
            .iter()
            .map(|w| w.value)
            .collect::<Vec<_>>(),
        vec![35.0, 40.0, 45.0, 50.0]
    );
    assert_eq!(visitors.estimated_shortfall, Some(32.5));
    assert_eq!(visitors.verdict, BaselineVerdict::BelowNormal);
    let conversions = find(IncidentMetricKind::Conversions);
    assert_eq!(
        (conversions.during, conversions.baseline_mean),
        (0.0, Some(6.0))
    );
    assert_eq!(conversions.verdict, BaselineVerdict::BelowNormal);
    let revenue = find(IncidentMetricKind::Revenue);
    assert_eq!(revenue.currency.as_deref(), Some("USD"));
    assert_eq!(
        (revenue.during, revenue.baseline_mean),
        (1_000.0, Some(3_000.0))
    );
    assert_eq!(revenue.estimated_shortfall, Some(2_000.0));

    // An unknown incident is a 404 carrying its id.
    let error = service
        .impact(
            project_id,
            &query(IncidentSource::UptimeIncident, Some(999_999)),
            Utc::now(),
        )
        .await
        .expect_err("unknown incident");
    assert!(
        matches!(error, InsightsError::ResourceNotFound { ref id, .. } if id == "999999"),
        "{error}"
    );
}

#[tokio::test]
async fn a_new_project_has_no_baseline_to_judge_against() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "incident-new").await;
    let now = Utc::now();
    let response = service(&db)
        .impact(
            project_id,
            &IncidentImpactQuery {
                start: Some(now - Duration::hours(2)),
                end: Some(now + Duration::hours(1)),
                ..query(IncidentSource::Window, None)
            },
            now,
        )
        .await
        .expect("impact");
    assert_eq!(response.baseline_weeks, 0);
    assert!(response.incident.ongoing);
    assert_eq!(response.incident.end, now);
    assert_eq!(response.metrics[0].verdict, BaselineVerdict::NotEnoughData);
    assert!(response
        .unavailable
        .iter()
        .any(|u| u.metric == IncidentMetricKind::Conversions
            && u.setup_path.as_deref() == Some("/projects/incident-new/analytics/conversions")));
}
