// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "What changed" against a migrated PostgreSQL: every candidate source is
//! raw SQL, so only a real database proves they run.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, Set, Statement};
use temps_analytics_events::services::AnalyticsEventsService;
use temps_analytics_funnels::goals::AnalyticsGoalService;
use temps_entities::{audit_logs, deployments, error_events, error_groups, status_incidents};

use super::service::WhatChangedService;
use super::types::*;
use crate::handlers::test_support::StubTraffic;
use crate::impact::{ImpactMetric, ImpactService};
use crate::persons::db_tests::{create_event, create_project, create_visitor, test_db};

async fn error_group(
    db: &DatabaseConnection,
    project_id: i32,
    title: &str,
    first_seen_hours_ago: i64,
) -> i32 {
    let now = Utc::now();
    error_groups::ActiveModel {
        title: Set(title.into()),
        error_type: Set("Error".into()),
        first_seen: Set(now - Duration::hours(first_seen_hours_ago)),
        last_seen: Set(now),
        total_count: Set(1),
        status: Set("unresolved".into()),
        ignore_user_count: Set(0),
        ignore_forever: Set(false),
        resolved_in_next_release: Set(false),
        issue_type: Set("error".into()),
        project_id: Set(project_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("error group")
    .id
}

async fn error_event(db: &DatabaseConnection, project_id: i32, group: i32, hours_ago: i64) {
    error_events::ActiveModel {
        error_group_id: Set(group),
        project_id: Set(project_id),
        fingerprint_hash: Set(format!("fp-{group}")),
        source: Set(Some("custom".into())),
        timestamp: Set(Utc::now() - Duration::hours(hours_ago)),
        exception_type: Set("Error".into()),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("error event");
}

#[tokio::test]
async fn fewer_visitors_are_explained_by_the_changes_and_the_channel_that_lost_them() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "what-changed").await;
    let now = Utc::now();

    // About 150 visitors on each of the five earlier days, six hours into
    // the same clock hours as now; 31 today, all from search.
    db.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE projects SET created_at = $2 WHERE id = $1",
        [project_id.into(), (now - Duration::days(30)).into()],
    ))
    .await
    .expect("backdate the project");
    for (day, visitors) in [150, 140, 160, 145, 155].into_iter().enumerate() {
        let day = day as i64 + 1;
        for i in 0..visitors {
            let visitor = create_visitor(
                db.as_ref(),
                project_id,
                env,
                &format!("v-{day}-{i}"),
                None,
                None,
                8,
            )
            .await;
            create_event(
                db.as_ref(),
                project_id,
                env,
                visitor,
                "page_view",
                None,
                "/",
                "Firefox",
                24 * day + 6,
            )
            .await;
            if day == 1 && i < 31 {
                create_event(
                    db.as_ref(),
                    project_id,
                    env,
                    visitor,
                    "page_view",
                    None,
                    "/",
                    "Firefox",
                    2,
                )
                .await;
            }
        }
    }
    db.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE events SET channel = 'Organic Search' WHERE project_id = $1",
        [project_id.into()],
    ))
    .await
    .expect("channel");

    let deployment = deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(env),
        slug: Set("d-what-changed".into()),
        state: Set("completed".into()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        ready_at: Set(Some(now - Duration::hours(12))),
        created_at: Set(now - Duration::hours(12)),
        updated_at: Set(now),
        commit_message: Set(Some("feat: new landing page\n\nbody".into())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("deployment")
    .id;
    audit_logs::ActiveModel {
        user_agent: Set("test".into()),
        operation_type: Set("FEATURE_FLAG_RULES_SET".into()),
        audit_date: Set(now - Duration::hours(10)),
        created_at: Set(now),
        data: Set(serde_json::json!({"project_id": project_id, "key": "checkout"}).to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("flag change");
    status_incidents::ActiveModel {
        project_id: Set(project_id),
        title: Set("Site down".into()),
        severity: Set("critical".into()),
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
    // One group fires more (1 -> 5), one is new (3), one fires less.
    let rising = error_group(db.as_ref(), project_id, "TypeError: rising", 40).await;
    let new = error_group(db.as_ref(), project_id, "TypeError: new", 2).await;
    let falling = error_group(db.as_ref(), project_id, "TypeError: falling", 40).await;
    error_event(db.as_ref(), project_id, rising, 30).await;
    for _ in 0..5 {
        error_event(db.as_ref(), project_id, rising, 2).await;
    }
    for _ in 0..3 {
        error_event(db.as_ref(), project_id, new, 2).await;
    }
    for _ in 0..4 {
        error_event(db.as_ref(), project_id, falling, 30).await;
    }

    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let events = Arc::new(AnalyticsEventsService::new(db.clone()));
    let impact = Arc::new(ImpactService::new(
        db.clone(),
        goals,
        events.clone(),
        Arc::new(StubTraffic),
    ));
    let service = WhatChangedService::new(db.clone(), impact, events, Arc::new(StubTraffic));
    let response = service
        .what_changed(
            project_id,
            &WhatChangedQuery {
                metric: ImpactMetric::Visitors,
                start: None,
                end: None,
                goal_id: None,
                limit: None,
            },
            true,
            true,
            Utc::now(),
        )
        .await
        .expect("what changed");

    assert_eq!(
        response.direction,
        MetricDirection::Worse,
        "{:?}",
        response.headline
    );
    assert!(
        response.unavailable.is_empty(),
        "{:?}",
        response.unavailable
    );
    assert_eq!(response.candidates_considered, 6);
    let kinds: Vec<(CauseKind, &str, f64)> = response
        .causes
        .iter()
        .map(|c| (c.kind, c.id.as_str(), c.score))
        .collect();
    let deployment_id = deployment.to_string();
    assert_eq!(
        kinds[0],
        (CauseKind::Deployment, deployment_id.as_str(), 1.0),
        "{kinds:?}"
    );
    assert_eq!(kinds[1].0, CauseKind::FlagChange, "{kinds:?}");
    assert_eq!(
        kinds[2],
        (CauseKind::ChannelShift, "Organic Search", 1.0),
        "{kinds:?}"
    );
    assert_eq!(kinds[3].0, CauseKind::UptimeIncident, "{kinds:?}");
    // The new group outranks the one that only rose; the falling one is
    // not a candidate.
    let new_id = new.to_string();
    let rising_id = rising.to_string();
    assert_eq!(
        (kinds[4].0, kinds[4].1),
        (CauseKind::ErrorGroup, new_id.as_str())
    );
    assert_eq!(
        (kinds[5].0, kinds[5].1),
        (CauseKind::ErrorGroup, rising_id.as_str())
    );
    let deploy = &response.causes[0];
    assert_eq!(deploy.title, "feat: new landing page");
    assert!(deploy.impact.is_some());
    assert_eq!(
        response.causes[1].api_path.as_deref(),
        Some(&*format!("/projects/{project_id}/flags/checkout"))
    );

    // A limit keeps the highest scores.
    let top = service
        .what_changed(
            project_id,
            &WhatChangedQuery {
                metric: ImpactMetric::Visitors,
                start: None,
                end: None,
                goal_id: None,
                limit: Some(2),
            },
            true,
            true,
            Utc::now(),
        )
        .await
        .expect("limited");
    assert_eq!(top.causes.len(), 2);
    assert_eq!(top.candidates_considered, 6);
}

/// The previous window is the headline's baseline, not the same hours of
/// earlier days: a drop from the hours just before is reported even when
/// earlier days were as quiet as now.
#[tokio::test]
async fn the_headline_compares_with_the_window_just_before() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "what-changed-previous").await;
    let now = Utc::now();
    db.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE projects SET created_at = $2 WHERE id = $1",
        [project_id.into(), (now - Duration::days(30)).into()],
    ))
    .await
    .expect("backdate the project");
    // The window is 3 to 1 hours ago; the previous one 5 to 3 hours ago.
    // 120 visitors then, 40 now, and 40 at the same hours on each of the
    // five earlier days.
    let mut groups = vec![("previous", 4, 120), ("now", 2, 40)];
    for day in 1..=5 {
        groups.push(("day", 24 * day + 2, 40));
    }
    for (label, hours_ago, visitors) in groups {
        for i in 0..visitors {
            let key = format!("v-{label}-{hours_ago}-{i}");
            let visitor = create_visitor(db.as_ref(), project_id, env, &key, None, None, 8).await;
            create_event(
                db.as_ref(),
                project_id,
                env,
                visitor,
                "page_view",
                None,
                "/",
                "Firefox",
                hours_ago,
            )
            .await;
        }
    }
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let events = Arc::new(AnalyticsEventsService::new(db.clone()));
    let impact = Arc::new(ImpactService::new(
        db.clone(),
        goals,
        events.clone(),
        Arc::new(StubTraffic),
    ));
    let service = WhatChangedService::new(db.clone(), impact, events, Arc::new(StubTraffic));
    let response = service
        .what_changed(
            project_id,
            &WhatChangedQuery {
                metric: ImpactMetric::Visitors,
                start: Some(now - Duration::hours(3)),
                end: Some(now - Duration::hours(1)),
                goal_id: None,
                limit: None,
            },
            true,
            true,
            Utc::now(),
        )
        .await
        .expect("what changed");
    let headline = response.headline.expect("headline");
    assert_eq!(
        (headline.before.sample_size, headline.after.sample_size),
        (120, 40),
        "{headline:?}"
    );
    assert_eq!(
        (headline.before.start, headline.before.end),
        (now - Duration::hours(5), now - Duration::hours(3))
    );
    assert_eq!(
        headline.interval.as_ref().map(|i| i.method.as_str()),
        Some("poisson_difference")
    );
    assert_eq!(headline.before.value, Some(60.0), "per hour");
    assert_eq!(response.direction, MetricDirection::Worse, "{headline:?}");
}
