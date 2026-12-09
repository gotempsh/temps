// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Retention through the insights service against a migrated PostgreSQL.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ConnectionTrait, Statement};
use temps_analytics_events::services::AnalyticsEventsService;

use super::service::{week_start, RetentionService};
use super::types::*;
use crate::common::StorageProfile;
use crate::error::InsightsError;
use crate::persons::db_tests::{create_event, create_project, create_visitor, test_db};

fn query(start: chrono::DateTime<Utc>) -> RetentionQuery {
    RetentionQuery {
        start_event: None,
        return_event: None,
        cohorts: Some(2),
        periods: Some(2),
        start: Some(start),
        environment_id: None,
        split: None,
        flag_key: None,
    }
}

#[tokio::test]
async fn weekly_cohorts_report_their_returns_and_cookieless_projects_are_refused() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "retention-insights").await;
    let real_now = Utc::now();
    // `now` is this Monday 00:00, so the weeks are the same whatever day
    // the test runs.
    let now = week_start(real_now);
    let first = now - Duration::weeks(2);
    let hours_ago = |at: chrono::DateTime<Utc>| (real_now - at).num_hours();
    let a = create_visitor(db.as_ref(), project_id, env, "ret-a", None, None, 30).await;
    let b = create_visitor(db.as_ref(), project_id, env, "ret-b", None, None, 30).await;
    // A joins in week 0 and returns in week 1; B joins in week 1.
    for (visitor, at) in [
        (a, first + Duration::hours(2)),
        (a, first + Duration::days(7) + Duration::hours(2)),
        (b, first + Duration::days(7) + Duration::hours(2)),
    ] {
        create_event(
            db.as_ref(),
            project_id,
            env,
            visitor,
            "page_view",
            None,
            "/",
            "Firefox",
            hours_ago(at),
        )
        .await;
    }
    let service = RetentionService::new(
        db.clone(),
        Arc::new(AnalyticsEventsService::new(db.clone())),
        StorageProfile::postgres_only(),
    );
    let response = service
        .retention(project_id, &query(first + Duration::days(3)), now)
        .await
        .expect("retention");
    assert_eq!(response.window_start, first);
    assert_eq!(response.start_event, "page_view");
    type Shape = Vec<(u32, i64, bool)>;
    let shape: Vec<(i64, Shape)> = response
        .cohorts
        .iter()
        .map(|c| {
            (
                c.visitors,
                c.periods
                    .iter()
                    .map(|p| (p.period, p.visitors, p.complete))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            (1, vec![(0, 1, true), (1, 1, true), (2, 0, false)]),
            (1, vec![(0, 1, true), (1, 0, false)]),
        ]
    );
    assert_eq!(response.cohorts[1].cohort_start, first + Duration::weeks(1));

    // A flag split without its key is refused before any query.
    let error = service
        .retention(
            project_id,
            &RetentionQuery {
                split: Some(RetentionSplitKind::FlagVariant),
                ..query(first)
            },
            now,
        )
        .await
        .expect_err("missing flag key");
    assert!(error.to_string().contains("flag_key"), "{error}");

    db.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = $1",
        [project_id.into()],
    ))
    .await
    .expect("cookieless");
    let error = service
        .retention(project_id, &query(first), now)
        .await
        .expect_err("cookieless");
    assert!(
        matches!(
            error,
            InsightsError::CookielessProject {
                feature: "Retention",
                ..
            }
        ),
        "{error}"
    );
}
