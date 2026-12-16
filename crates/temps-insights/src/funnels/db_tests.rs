// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Drop-off against a migrated PostgreSQL: the funnel SQL is the funnels
//! crate's, joined here with errors, devices and replays.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, Set, Statement,
};
use temps_analytics_funnels::services::{CreateFunnelRequest, CreateFunnelStep, FunnelService};
use temps_entities::{error_events, error_groups, events};

use super::service::DropOffService;
use super::types::DropOffQuery;
use crate::common::StorageProfile;
use crate::persons::db_tests::{create_project, create_visitor, test_db};

#[allow(
    clippy::too_many_arguments,
    reason = "test fixture: one argument per event column the scenario varies"
)]
async fn event(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    visitor_id: i32,
    session: &str,
    name: &str,
    browser: &str,
    minutes_ago: i64,
) {
    events::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(Some(environment_id)),
        session_id: Set(Some(session.to_string())),
        visitor_id: Set(Some(visitor_id)),
        event_type: Set("custom".to_string()),
        event_name: Set(Some(name.to_string())),
        pathname: Set("/checkout".to_string()),
        page_path: Set("/checkout".to_string()),
        hostname: Set("shop.example".to_string()),
        href: Set("https://shop.example/checkout".to_string()),
        timestamp: Set(Utc::now() - Duration::minutes(minutes_ago)),
        browser: Set(Some(browser.to_string())),
        device_type: Set(Some("desktop".to_string())),
        is_crawler: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("event");
}

#[tokio::test]
async fn sessions_that_dropped_are_compared_with_those_that_continued() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "drop-off").await;
    let funnels = Arc::new(FunnelService::new(db.clone()));
    let funnel_id = funnels
        .create_funnel(
            project_id,
            CreateFunnelRequest {
                name: "Checkout".into(),
                description: None,
                steps: ["view_cart", "pay", "confirm"]
                    .into_iter()
                    .map(|name| CreateFunnelStep {
                        event_name: name.into(),
                        event_filter: vec![],
                    })
                    .collect(),
            },
        )
        .await
        .expect("funnel");

    let now = Utc::now();
    let group = error_groups::ActiveModel {
        title: Set("TypeError: card is undefined".into()),
        error_type: Set("TypeError".into()),
        first_seen: Set(now - Duration::hours(2)),
        last_seen: Set(now),
        total_count: Set(2),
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
    .insert(db.as_ref())
    .await
    .expect("error group");

    // Two sessions pay on Firefox; two stop at the cart on Safari and hit
    // the error there.
    let mut dropped_visitor = None;
    for (index, (browser, pays)) in [
        ("Firefox", true),
        ("Firefox", true),
        ("Safari", false),
        ("Safari", false),
    ]
    .into_iter()
    .enumerate()
    {
        let visitor = create_visitor(
            db.as_ref(),
            project_id,
            environment_id,
            &format!("d{index}"),
            None,
            None,
            1,
        )
        .await;
        let session = format!("checkout-{index}");
        event(
            db.as_ref(),
            project_id,
            environment_id,
            visitor,
            &session,
            "view_cart",
            browser,
            30,
        )
        .await;
        if pays {
            event(
                db.as_ref(),
                project_id,
                environment_id,
                visitor,
                &session,
                "pay",
                browser,
                25,
            )
            .await;
        } else {
            dropped_visitor = Some(visitor);
            error_events::ActiveModel {
                error_group_id: Set(group.id),
                project_id: Set(project_id),
                visitor_id: Set(Some(visitor)),
                fingerprint_hash: Set("fp".into()),
                source: Set(Some("custom".into())),
                timestamp: Set(now - Duration::minutes(28)),
                exception_type: Set("TypeError".into()),
                created_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("error event");
        }
    }

    // The last dropped session was recorded, starting just before its
    // first event.
    let dropped_visitor = dropped_visitor.expect("a session dropped");
    let replay = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO session_replay_sessions (session_replay_id, visitor_id, project_id, created_at, \
                                                  url, duration, is_active) \
             VALUES ('rec-cart-1', $1, $2, now() - interval '31 minutes', '/checkout', 60000, false) \
             RETURNING id",
            vec![dropped_visitor.into(), project_id.into()],
        ))
        .await
        .expect("insert replay")
        .expect("row");
    let replay_id: i32 = replay.try_get("", "id").expect("id");

    let service = DropOffService::new(db.clone(), funnels, StorageProfile::postgres_only());
    let query = |step| DropOffQuery {
        step,
        start: None,
        end: None,
        environment_id: None,
    };
    let response = service
        .explain(project_id, funnel_id, &query(1), Utc::now())
        .await
        .expect("drop-off");
    assert_eq!(
        (response.reached, response.continued, response.dropped),
        (4, 2, 2)
    );
    assert_eq!(
        (response.sampled_continued, response.sampled_dropped),
        (2, 2)
    );
    assert_eq!(
        (
            response.step_name.as_str(),
            response.next_step_name.as_str()
        ),
        ("view_cart", "pay")
    );

    let error = &response.errors[0];
    assert_eq!(error.error_group_id, group.id);
    assert_eq!((error.continued_sessions, error.dropped_sessions), (0, 2));
    assert_eq!(error.dropped_share, 1.0);

    // A replay names the record and visitor its console page takes.
    assert!(response.replays.continued.is_empty());
    let recorded = &response.replays.dropped[0];
    assert_eq!(
        (
            recorded.id,
            recorded.visitor_id,
            recorded.session_replay_id.as_str()
        ),
        (replay_id, dropped_visitor, "rec-cart-1")
    );

    let safari = response
        .browsers
        .iter()
        .find(|b| b.value == "Safari")
        .expect("safari");
    assert_eq!((safari.continued_share, safari.dropped_share), (0.0, 1.0));
    let latency = response
        .latency
        .as_ref()
        .expect("request logs are in PostgreSQL");
    assert_eq!(
        (latency.continued_requests, latency.dropped_requests),
        (0, 0)
    );
    assert!(response.findings[0].starts_with("2 of 4 sessions (50.0%) stopped at view_cart"));
    assert!(response
        .findings
        .iter()
        .any(|f| f.contains("TypeError: card is undefined")));

    // The last step has nothing after it; another project's funnel is not found.
    let error = service
        .explain(project_id, funnel_id, &query(3), Utc::now())
        .await
        .expect_err("last step");
    assert!(error.to_string().contains("between 1 and 2"), "{error}");
    let error = service
        .explain(project_id + 1, funnel_id, &query(1), Utc::now())
        .await
        .expect_err("foreign funnel");
    assert!(
        error
            .to_string()
            .contains(&format!("Funnel {funnel_id} not found")),
        "{error}"
    );

    // With request logs in ClickHouse, latency is reported unavailable.
    let service = DropOffService::new(
        db.clone(),
        Arc::new(FunnelService::new(db.clone())),
        StorageProfile::clickhouse(),
    );
    let response = service
        .explain(project_id, funnel_id, &query(1), Utc::now())
        .await
        .expect("drop-off");
    assert!(response.latency.is_none());
    assert_eq!(response.unavailable[0].section, "latency");
}
