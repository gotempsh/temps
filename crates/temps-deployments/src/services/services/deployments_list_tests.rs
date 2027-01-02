// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The deployments list: what it marks as current, and how many statements it
//! takes.

use std::sync::{Arc, Mutex};

use super::tests::{create_deployment_service_for_test, setup_test_data};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use temps_database::DbConnection;
use temps_entities::environments;
use temps_test_utils::TestDatabase;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn test_database() -> Result<Option<TestDatabase>, Box<dyn std::error::Error>> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Ok(Some(db)),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping the deployments list test: {error}");
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Deployments `first..=last` of an environment, each created a minute after
/// the one before.
async fn insert_deployments(
    db: &TestDatabase,
    project_id: i32,
    environment_id: i32,
    first: i32,
    last: i32,
) -> TestResult {
    db.execute_sql(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, created_at, updated_at) \
         SELECT i, {project_id}, {environment_id}, 'listed-' || i, 'completed', '{{}}'::json, \
                now() + i * interval '1 minute', now() \
         FROM generate_series({first}, {last}) i"
    ))
    .await?;
    Ok(())
}

/// An environment of a project whose current deployment is `current`, deleted
/// or not.
async fn insert_environment(
    db: &TestDatabase,
    id: i32,
    project_id: i32,
    current: Option<i32>,
    deleted: bool,
) -> TestResult {
    let current = current.map_or("NULL".to_string(), |id| id.to_string());
    let deleted_at = if deleted { "now()" } else { "NULL" };
    db.execute_sql(&format!(
        "INSERT INTO environments (id, name, slug, subdomain, host, upstreams, project_id, \
                                   current_deployment_id, deleted_at, created_at, updated_at) \
         VALUES ({id}, 'Environment {id}', 'environment-{id}', 'environment-{id}', '', '[]'::json, \
                 {project_id}, {current}, {deleted_at}, now(), now())"
    ))
    .await?;
    Ok(())
}

/// Whether a deployment is the current one of any environment of the project,
/// as the list used to ask for each of its rows.
async fn is_current_read_alone(
    db: &DbConnection,
    project_id: i32,
    deployment_id: i32,
) -> Result<bool, sea_orm::DbErr> {
    Ok(environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(project_id))
        .filter(environments::Column::CurrentDeploymentId.eq(deployment_id))
        .one(db)
        .await?
        .is_some())
}

#[tokio::test]
async fn the_deployments_list_takes_the_same_statements_however_many_rows_it_has() -> TestResult {
    let Some(test_db) = test_database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await?;
    insert_deployments(&test_db, project.id, environment.id, 1001, 1120).await?;

    let statements = Arc::new(Mutex::new(Vec::new()));
    let mut counted = sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(
        db.get_postgres_connection_pool().clone(),
    );
    let recorded = statements.clone();
    counted.set_metric_callback(move |info| {
        recorded.lock().unwrap().push(info.statement.sql.clone());
    });
    // Only the list's own statements are recorded: the test service also polls
    // the environments and reads the settings, on the connection it was made
    // with.
    let mut service = create_deployment_service_for_test(db.clone());
    service.db = Arc::new(counted);

    for rows in [1, 10, 100] {
        statements.lock().unwrap().clear();
        let list = service
            .get_project_deployments(project.id, Some(1), Some(rows), None)
            .await?;
        assert_eq!(list.deployments.len(), rows as usize);
        let read = statements.lock().unwrap().clone();
        // The total, the page, its environments, their custom domains, their
        // hostnames, and which deployments are current.
        assert_eq!(read.len(), 6, "statements for {rows} rows: {read:#?}");
    }
    Ok(())
}

#[tokio::test]
async fn the_deployments_list_marks_the_current_deployment_of_every_environment() -> TestResult {
    let Some(test_db) = test_database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, never_current) = setup_test_data(&db).await?;
    let first = environment.id;
    insert_deployments(&test_db, project.id, first, 1001, 1004).await?;
    test_db
        .execute_sql(&format!(
            "UPDATE environments SET current_deployment_id = 1003 WHERE id = {first}"
        ))
        .await?;
    // Another environment serves deployment 1002, which was built for the
    // first one, and not its own 1011.
    insert_environment(&test_db, 501, project.id, Some(1002), false).await?;
    insert_deployments(&test_db, project.id, 501, 1011, 1011).await?;
    // One has nothing current, and a deleted one still names its last.
    insert_environment(&test_db, 502, project.id, None, false).await?;
    insert_deployments(&test_db, project.id, 502, 1021, 1021).await?;
    insert_environment(&test_db, 503, project.id, None, true).await?;
    insert_deployments(&test_db, project.id, 503, 1031, 1032).await?;
    test_db
        .execute_sql("UPDATE environments SET current_deployment_id = 1032 WHERE id = 503")
        .await?;
    // An environment of another project naming this project's deployment says
    // nothing about it here.
    test_db
        .execute_sql(&format!(
            "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
             SELECT {0} + 1000, 'Neighbour', 'neighbour', repo_name, repo_owner, directory, main_branch, preset, now(), now() \
             FROM projects WHERE id = {0}",
            project.id
        ))
        .await?;
    insert_environment(&test_db, 504, project.id + 1000, Some(1001), false).await?;

    let service = create_deployment_service_for_test(db.clone());
    let listed = |environment_id: Option<i32>, page: i64, per_page: i64| {
        let service = &service;
        let db = &db;
        async move {
            let list = service
                .get_project_deployments(project.id, Some(page), Some(per_page), environment_id)
                .await?;
            for deployment in &list.deployments {
                assert_eq!(
                    deployment.is_current,
                    is_current_read_alone(db, project.id, deployment.id).await?,
                    "deployment {}",
                    deployment.id
                );
            }
            Ok::<_, Box<dyn std::error::Error>>(
                list.deployments
                    .iter()
                    .map(|deployment| (deployment.id, deployment.is_current))
                    .collect::<Vec<_>>(),
            )
        }
    };

    let all = vec![
        (1032, true),
        (1031, false),
        (1021, false),
        (1011, false),
        (1004, false),
        (1003, true),
        (1002, true),
        (1001, false),
        (never_current.id, false),
    ];
    assert_eq!(listed(None, 1, 100).await?, all);
    // The same flags page by page, and with the environment filter: 1002 is
    // current in the other environment only.
    assert_eq!(listed(None, 1, 5).await?, all[..5]);
    assert_eq!(listed(None, 2, 5).await?, all[5..]);
    assert_eq!(listed(None, 3, 5).await?, vec![]);
    assert_eq!(listed(Some(first), 1, 100).await?, all[4..]);
    assert_eq!(listed(Some(501), 1, 100).await?, vec![(1011, false)]);
    assert_eq!(listed(Some(502), 1, 100).await?, vec![(1021, false)]);
    assert_eq!(
        listed(Some(503), 1, 100).await?,
        vec![(1032, true), (1031, false)]
    );
    Ok(())
}
