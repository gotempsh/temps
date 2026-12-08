// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! CSV export against a migrated PostgreSQL.

use std::sync::Arc;

use chrono::{Duration, Utc};
use futures_util::StreamExt;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, Set};
use temps_analytics_events::services::AnalyticsEventsService;
use temps_analytics_funnels::services::FunnelService;
use temps_entities::{funnel_steps, funnels};

use super::service::{CsvExport, ExportService, TRUNCATED_MARKER};
use super::types::*;
use crate::error::InsightsError;
use crate::persons::db_tests::{create_event, create_project, create_visitor, test_db};

fn service(db: &Arc<DatabaseConnection>) -> ExportService {
    ExportService::new(
        db.clone(),
        Arc::new(AnalyticsEventsService::new(db.clone())),
        Arc::new(FunnelService::new(db.clone())),
    )
}

fn events_query(max_rows: Option<u64>) -> EventExportQuery {
    EventExportQuery {
        start: None,
        end: None,
        event_name: None,
        environment_id: None,
        include_crawlers: None,
        max_rows,
        after_id: None,
    }
}

async fn text(export: CsvExport) -> String {
    let mut out = Vec::new();
    let mut body = export.body;
    while let Some(chunk) = body.next().await {
        out.extend_from_slice(&chunk.expect("chunk"));
    }
    String::from_utf8(out).expect("utf-8")
}

#[tokio::test]
async fn events_stream_oldest_first_and_stop_at_max_rows() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "export-a").await;
    let visitor = create_visitor(db.as_ref(), project_id, env, "v-1", None, None, 1).await;
    for (hours, name, path) in [
        (3, None, "/"),
        (2, Some("signup"), "=SUM(A1)"),
        (1, None, "/pricing"),
    ] {
        create_event(
            db.as_ref(),
            project_id,
            env,
            visitor,
            if name.is_some() {
                "custom"
            } else {
                "page_view"
            },
            name,
            path,
            "Firefox",
            hours,
        )
        .await;
    }
    let service = service(&db);
    let export = service
        .events(project_id, &events_query(None), Utc::now())
        .await
        .expect("export");
    assert!(export
        .file_name
        .starts_with(&format!("events-{project_id}-")));
    let csv = text(export).await;
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), 4, "{csv}");
    assert!(lines[0].starts_with("id,timestamp,environment_id,session_id"));
    assert!(lines[1].contains(",page_view,") && lines[1].contains(",/,"));
    assert!(lines[2].contains(",signup,\"'=SUM(A1)\","), "{}", lines[2]);
    assert!(lines[3].contains("/pricing"));
    assert!(
        !csv.contains("site.example"),
        "no full URL or host is exported"
    );

    let capped = service
        .events(project_id, &events_query(Some(2)), Utc::now())
        .await
        .expect("capped");
    assert_eq!(capped.truncated, Some(true), "a third event is left out");
    let capped = text(capped).await;
    let lines: Vec<&str> = capped.lines().collect();
    assert_eq!(lines.len(), 4, "header, two events, the marker: {capped}");
    assert!(lines[2].contains(",signup,"), "{capped}");
    let second_id = lines[2].split(',').next().expect("id");
    assert!(
        lines[3].starts_with(&format!("\"{TRUNCATED_MARKER}: stopped at max_rows=2"))
            && lines[3].contains(&format!("&after_id={second_id}")),
        "the marker names where to resume: {}",
        lines[3]
    );

    // Exactly as many events as max_rows: complete, no marker.
    let exact = service
        .events(project_id, &events_query(Some(3)), Utc::now())
        .await
        .expect("exact");
    assert_eq!(exact.truncated, Some(false));
    let exact = text(exact).await;
    assert_eq!(exact.lines().count(), 4, "{exact}");
    assert!(!exact.contains(TRUNCATED_MARKER), "{exact}");

    let signups = text(
        service
            .events(
                project_id,
                &EventExportQuery {
                    event_name: Some("signup".into()),
                    ..events_query(None)
                },
                Utc::now(),
            )
            .await
            .expect("signups"),
    )
    .await;
    assert_eq!(signups.lines().count(), 2);
}

#[tokio::test]
async fn a_missing_project_is_not_found_rather_than_an_empty_file() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let error = service(&db)
        .events(999_999, &events_query(None), Utc::now())
        .await
        .err()
        .expect("no project");
    assert!(
        matches!(
            error,
            InsightsError::ProjectNotFound {
                project_id: 999_999
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn a_third_concurrent_event_export_is_refused_until_one_ends() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "export-b").await;
    let service = service(&db);
    let first = service
        .events(project_id, &events_query(None), Utc::now())
        .await
        .expect("first");
    let _second = service
        .events(project_id, &events_query(None), Utc::now())
        .await
        .expect("second");
    let third = service
        .events(project_id, &events_query(None), Utc::now())
        .await;
    assert!(
        matches!(third, Err(InsightsError::Busy { limit: 2, .. })),
        "a third export must wait"
    );
    // Dropping a stream (a finished or disconnected download) frees its slot.
    drop(first);
    service
        .events(project_id, &events_query(None), Utc::now())
        .await
        .expect("after one ended");
}

#[tokio::test]
async fn a_funnel_of_another_project_is_not_found_and_an_own_one_exports() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "export-c").await;
    let (other_project, _) = create_project(db.as_ref(), "export-d").await;
    let now = Utc::now();
    let funnel = funnels::ActiveModel {
        project_id: Set(project_id),
        name: Set("Signup".into()),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("funnel");
    for (order, name) in [(1, "page_view"), (2, "signup")] {
        funnel_steps::ActiveModel {
            funnel_id: Set(funnel.id),
            step_order: Set(order),
            event_name: Set(name.into()),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("step");
    }
    let visitor = create_visitor(db.as_ref(), project_id, env, "v-f", None, None, 1).await;
    create_event(
        db.as_ref(),
        project_id,
        env,
        visitor,
        "page_view",
        Some("page_view"),
        "/",
        "Firefox",
        2,
    )
    .await;
    let service = service(&db);
    let query = FunnelExportQuery {
        start: Some(now - Duration::days(1)),
        end: Some(now),
        environment_id: None,
    };
    let hidden = service
        .funnel(other_project, funnel.id, &query, now)
        .await
        .err()
        .expect("another project's funnel");
    assert!(
        matches!(&hidden, InsightsError::ResourceNotFound { id, .. } if *id == funnel.id.to_string()),
        "{hidden}"
    );
    let csv = text(
        service
            .funnel(project_id, funnel.id, &query, now)
            .await
            .expect("own funnel"),
    )
    .await;
    let lines: Vec<&str> = csv.lines().collect();
    assert!(lines[0].starts_with("step,step_name,completions"), "{csv}");
    assert_eq!(lines.len(), 3, "{csv}");
    assert!(lines[1].starts_with("1,page_view,"), "{csv}");
}

#[tokio::test]
async fn a_client_that_stops_reading_loses_its_export_slot() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "export-stall").await;
    let visitor = create_visitor(db.as_ref(), project_id, env, "v-s", None, None, 1).await;
    for hours in [3, 2] {
        create_event(
            db.as_ref(),
            project_id,
            env,
            visitor,
            "page_view",
            None,
            "/",
            "Firefox",
            hours,
        )
        .await;
    }
    let service = service(&db).with_limits(
        std::time::Duration::from_millis(150),
        std::time::Duration::from_secs(60),
    );
    // Two clients start downloads and never read them, nor disconnect.
    let stalled = service
        .events(project_id, &events_query(Some(1)), Utc::now())
        .await
        .expect("first");
    let _also_stalled = service
        .events(project_id, &events_query(Some(1)), Utc::now())
        .await
        .expect("second");
    assert!(matches!(
        service
            .events(project_id, &events_query(None), Utc::now())
            .await,
        Err(InsightsError::Busy { .. })
    ));
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let csv = text(
        service
            .events(project_id, &events_query(None), Utc::now())
            .await
            .expect("the stalled exports freed their slots"),
    )
    .await;
    assert_eq!(csv.lines().count(), 3, "{csv}");
    // The stalled body ends with an error instead of resuming.
    let mut body = stalled.body;
    let first = body.next().await.expect("an item");
    let error = first.expect_err("a stalled export is cut off");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    assert!(body.next().await.is_none());
}

/// A truncated export resumes from its `#truncated` row even when the next
/// event is in the same millisecond: nothing is repeated or skipped.
#[tokio::test]
async fn a_truncated_export_resumes_within_one_millisecond() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, env) = create_project(db.as_ref(), "export-resume").await;
    let visitor = create_visitor(db.as_ref(), project_id, env, "v-1", None, None, 1).await;
    for path in ["/first", "/second"] {
        create_event(
            db.as_ref(),
            project_id,
            env,
            visitor,
            "page_view",
            None,
            path,
            "Firefox",
            1,
        )
        .await;
    }
    // Both in one millisecond, with the microseconds PostgreSQL keeps.
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE events SET timestamp = date_trunc('milliseconds', now() - interval '1 hour') \
             + interval '250 microseconds' WHERE project_id = $1",
        [project_id.into()],
    ))
    .await
    .expect("same instant");
    let service = service(&db);
    let first = service
        .events(project_id, &events_query(Some(1)), Utc::now())
        .await
        .expect("first");
    assert_eq!(first.truncated, Some(true));
    let first = text(first).await;
    assert!(first.contains("/first"), "{first}");
    let marker = first.lines().last().expect("marker");
    let (start, after_id) = marker
        .split_once("start=")
        .and_then(|(_, rest)| rest.trim_end_matches([',', '"']).split_once("&after_id="))
        .expect("resume parameters");

    let rest = service
        .events(
            project_id,
            &EventExportQuery {
                start: Some(start.parse().expect("start")),
                after_id: Some(after_id.parse().expect("after_id")),
                ..events_query(Some(1))
            },
            Utc::now(),
        )
        .await
        .expect("resume");
    assert_eq!(rest.truncated, Some(false), "one event is left");
    let rest = text(rest).await;
    assert_eq!(rest.lines().count(), 2, "{rest}");
    assert!(rest.contains("/second"), "{rest}");

    let error = service
        .events(
            project_id,
            &EventExportQuery {
                after_id: Some(1),
                ..events_query(None)
            },
            Utc::now(),
        )
        .await
        .err()
        .expect("after_id needs start");
    assert!(error.to_string().contains("start"), "{error}");
}
