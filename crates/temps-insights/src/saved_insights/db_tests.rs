// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saved insights against a migrated PostgreSQL.

use std::sync::Arc;

use chrono::Utc;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, Set};
use temps_entities::{deployments, funnel_steps, funnels};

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

/// A funnel of `steps` steps in the project.
async fn create_funnel(db: &DatabaseConnection, project_id: i32, steps: i32) -> i32 {
    let now = Utc::now();
    let funnel = funnels::ActiveModel {
        project_id: Set(project_id),
        name: Set("Signup".into()),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("funnel");
    for order in 1..=steps {
        funnel_steps::ActiveModel {
            funnel_id: Set(funnel.id),
            step_order: Set(order),
            event_name: Set(format!("step_{order}")),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("step");
    }
    funnel.id
}

fn funnel_drop_off(name: &str, funnel_id: i32, step: u32) -> CreateSavedInsightRequest {
    CreateSavedInsightRequest {
        name: name.into(),
        description: None,
        definition: SavedInsightDefinition::FunnelDropOff {
            funnel_id,
            step,
            window_days: None,
            environment_id: None,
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
                    funnel_id: create_funnel(db.as_ref(), project_id, 2).await,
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

/// #2491: a definition naming a funnel or change that is not there, or a
/// step the funnel does not have, is refused when it is saved, with the
/// answer running it would give, not stored to fail on every run.
#[tokio::test]
async fn a_definition_that_cannot_run_is_refused_when_saved() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "saved-refs-a").await;
    let (other_project, _) = create_project(db.as_ref(), "saved-refs-b").await;
    let funnel = create_funnel(db.as_ref(), project_id, 2).await;
    let service = SavedInsightService::new(db.clone());
    let now = Utc::now();

    // Another project's funnel is not found here.
    let error = service
        .create(other_project, funnel_drop_off("x", funnel, 1), None, now)
        .await
        .expect_err("another project's funnel");
    assert!(
        matches!(&error, InsightsError::ResourceNotFound { resource: "Funnel", id, .. } if *id == funnel.to_string()),
        "{error}"
    );
    // A step with no next step to drop off before.
    let error = service
        .create(project_id, funnel_drop_off("y", funnel, 9), None, now)
        .await
        .expect_err("step out of range");
    assert!(
        matches!(&error, InsightsError::Validation { .. })
            && error.to_string().contains("step must be between 1 and 1"),
        "{error}"
    );
    let error = service
        .create(other_project, funnel_drop_off("z", 424_242, 1), None, now)
        .await
        .expect_err("no such funnel");
    assert!(error.to_string().contains("424242"), "{error}");
    let missing_deployment = CreateSavedInsightRequest {
        name: "i".into(),
        description: None,
        definition: serde_json::from_str(
            r#"{"kind":"impact","change_kind":"deployment","change_id":99999}"#,
        )
        .expect("impact definition"),
    };
    let error = service
        .create(other_project, missing_deployment, None, now)
        .await
        .expect_err("no such deployment");
    assert!(
        matches!(&error, InsightsError::ResourceNotFound { resource: "Deployment", id, .. } if id == "99999"),
        "{error}"
    );

    // An edit is held to the same rule.
    let saved = service
        .create(project_id, funnel_drop_off("ok", funnel, 1), None, now)
        .await
        .expect("a runnable drop-off");
    let error = service
        .update(
            project_id,
            saved.id,
            UpdateSavedInsightRequest {
                name: None,
                description: None,
                definition: Some(funnel_drop_off("ok", funnel, 2).definition),
            },
            now,
        )
        .await
        .expect_err("edit to the last step");
    assert!(
        matches!(&error, InsightsError::Validation { .. }),
        "{error}"
    );

    let deployment = deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set("saved-refs-deployment".to_string()),
        state: Set("completed".to_string()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        ready_at: Set(Some(now)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("deployment");
    service
        .create(
            project_id,
            CreateSavedInsightRequest {
                name: "deploy".into(),
                description: None,
                definition: serde_json::from_str(&format!(
                    r#"{{"kind":"impact","change_kind":"deployment","change_id":{}}}"#,
                    deployment.id
                ))
                .expect("impact definition"),
            },
            None,
            now,
        )
        .await
        .expect("a deployment in the project");
    let kept = service
        .list(other_project, &list_query(None), now)
        .await
        .expect("list");
    assert_eq!(kept.total, 0, "nothing refused was stored");
}
