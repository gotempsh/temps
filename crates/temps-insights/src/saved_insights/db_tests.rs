// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saved insights against a migrated PostgreSQL.

use std::sync::Arc;

use chrono::Utc;
use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::service::SavedInsightService;
use super::types::*;
use crate::error::InsightsError;
use crate::impact::ImpactMetric;
use crate::persons::db_tests::{create_project, test_db};

fn what_changed(name: &str) -> CreateSavedInsightRequest {
    CreateSavedInsightRequest {
        name: name.into(),
        description: Some("Why visitors moved".into()),
        definition: SavedInsightDefinition::WhatChanged {
            metric: ImpactMetric::Visitors,
            window_hours: Some(12),
            goal_id: None,
            limit: None,
        },
    }
}

fn list_query(kind: Option<&str>) -> SavedInsightListQuery {
    SavedInsightListQuery {
        kind: kind.map(str::to_string),
        page: None,
        page_size: None,
    }
}

#[tokio::test]
async fn saved_insights_are_kept_per_project_with_unique_names() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "saved-a").await;
    let (other_project, _) = create_project(db.as_ref(), "saved-b").await;
    let service = SavedInsightService::new(db.clone());
    let now = Utc::now();

    let created = service
        .create(project_id, what_changed("Visitors"), None, now)
        .await
        .expect("create");
    assert_eq!(created.run_operation_id, "explain_what_changed");
    assert!(created.run_path.starts_with(&format!(
        "/projects/{project_id}/insights/what-changed?metric=visitors&start="
    )));

    let duplicate = service
        .create(project_id, what_changed(" Visitors "), None, now)
        .await
        .expect_err("duplicate name");
    assert!(
        matches!(duplicate, InsightsError::Conflict { .. }),
        "{duplicate}"
    );
    // The same name in another project is fine.
    service
        .create(other_project, what_changed("Visitors"), None, now)
        .await
        .expect("other project");

    let breakdown = service
        .create(
            project_id,
            CreateSavedInsightRequest {
                name: "Browsers".into(),
                description: None,
                definition: serde_json::from_str(r#"{"kind":"breakdown","group_by":"browser"}"#)
                    .unwrap(),
            },
            None,
            now,
        )
        .await
        .expect("breakdown");

    let all = service
        .list(project_id, &list_query(None), now)
        .await
        .expect("list");
    assert_eq!((all.total, all.total_pages), (2, 1));
    assert_eq!(all.items[0].id, breakdown.id, "newest first");
    let only = service
        .list(project_id, &list_query(Some("breakdown")), now)
        .await
        .expect("filtered");
    assert_eq!(only.total, 1);
    assert!(service
        .list(project_id, &list_query(Some("sql")), now)
        .await
        .is_err());

    // Another project's id is not found here.
    let hidden = service
        .get(other_project, created.id, now)
        .await
        .expect_err("cross project");
    assert!(
        hidden.to_string().contains(&created.id.to_string()),
        "{hidden}"
    );

    let updated = service
        .update(
            project_id,
            created.id,
            UpdateSavedInsightRequest {
                name: Some("Visitor moves".into()),
                description: Some(String::new()),
                definition: Some(SavedInsightDefinition::FunnelDropOff {
                    funnel_id: 9,
                    step: 1,
                    window_days: Some(7),
                    environment_id: None,
                }),
            },
            now,
        )
        .await
        .expect("update");
    assert_eq!(updated.name, "Visitor moves");
    assert_eq!(updated.description, None);
    assert_eq!(updated.run_operation_id, "explain_funnel_drop_off");
    let renamed_into_taken = service
        .update(
            project_id,
            created.id,
            UpdateSavedInsightRequest {
                name: Some("Browsers".into()),
                description: None,
                definition: None,
            },
            now,
        )
        .await
        .expect_err("taken name");
    assert!(matches!(renamed_into_taken, InsightsError::Conflict { .. }));

    let deleted = service
        .delete(project_id, created.id, now)
        .await
        .expect("delete");
    assert_eq!(deleted.name, "Visitor moves");
    assert!(service.get(project_id, created.id, now).await.is_err());
}

#[tokio::test]
async fn an_unreadable_stored_definition_is_reported_with_its_id() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "saved-c").await;
    let service = SavedInsightService::new(db.clone());
    let created = service
        .create(project_id, what_changed("Broken"), None, Utc::now())
        .await
        .expect("create");
    db.execute_unprepared(&format!(
        "UPDATE saved_insights SET definition = '{{\"kind\":\"gone\"}}' WHERE id = {}",
        created.id
    ))
    .await
    .expect("corrupt");
    let error = service
        .get(project_id, created.id, Utc::now())
        .await
        .expect_err("unreadable");
    assert!(
        error
            .to_string()
            .contains(&format!("saved insight {}", created.id)),
        "{error}"
    );
}

#[tokio::test]
async fn a_missing_project_is_reported_as_such() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let service = SavedInsightService::new(test_db.connection_arc());
    let error = service
        .create(999_999, what_changed("Nowhere"), None, Utc::now())
        .await
        .expect_err("no project");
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
async fn concurrent_creates_never_keep_more_than_the_cap() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "saved-cap").await;
    let below = MAX_SAVED_INSIGHTS_PER_PROJECT - 1;
    db.execute_unprepared(&format!(
        "INSERT INTO saved_insights (project_id, name, kind, definition, created_at, updated_at) \
         SELECT {project_id}, 'seed ' || n, 'what_changed', \
                '{{\"kind\":\"what_changed\",\"metric\":\"visitors\"}}'::jsonb, now(), now() \
         FROM generate_series(1, {below}) n"
    ))
    .await
    .expect("seed");
    let service = Arc::new(SavedInsightService::new(db.clone()));
    // Twenty creates race for the one free place.
    let tasks: Vec<_> = (0..20)
        .map(|n| {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .create(
                        project_id,
                        what_changed(&format!("race {n}")),
                        None,
                        Utc::now(),
                    )
                    .await
            })
        })
        .collect();
    let mut created = 0;
    for task in tasks {
        match task.await.expect("task") {
            Ok(_) => created += 1,
            Err(InsightsError::Conflict { message, .. }) => {
                assert!(message.contains("the most allowed"), "{message}")
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert_eq!(created, 1, "exactly one create takes the last place");
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT COUNT(*)::bigint AS n FROM saved_insights WHERE project_id = {project_id}"
            ),
        ))
        .await
        .expect("count")
        .expect("row")
        .try_get::<i64>("", "n")
        .expect("n");
    assert_eq!(kept as u64, MAX_SAVED_INSIGHTS_PER_PROJECT);
}
