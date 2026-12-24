// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting a project closes the failed-deployment alarms it leaves behind.

use super::*;
use sea_orm::{ActiveModelTrait, Set};
use temps_entities::{environments, preset::Preset, upstream_config::UpstreamList};

/// A project called `slug`, its production environment and a deployment of
/// it that failed pulling its image.
async fn project_with_failed_deployment(
    db: &Arc<DatabaseConnection>,
    slug: &str,
) -> (projects::Model, environments::Model, deployments::Model) {
    let now = chrono::Utc::now();
    let project = projects::ActiveModel {
        name: Set(slug.to_string()),
        slug: Set(slug.to_string()),
        repo_owner: Set("owner".to_string()),
        repo_name: Set(slug.to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::NextJs),
        directory: Set("/".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        is_deleted: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("project");
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".to_string()),
        slug: Set("production".to_string()),
        host: Set(String::new()),
        subdomain: Set(format!("{slug}-production")),
        upstreams: Set(UpstreamList::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("environment");
    let deployment = another_failed_deployment(db, &environment, &format!("{slug}-failed")).await;
    (project, environment, deployment)
}

/// The ID of the alarm stored last.
async fn newest_alarm(db: &Arc<DatabaseConnection>) -> i32 {
    alarms::Entity::find()
        .order_by_desc(alarms::Column::Id)
        .one(db.as_ref())
        .await
        .expect("alarm query")
        .expect("an alarm was stored")
        .id
}

async fn alarm(db: &Arc<DatabaseConnection>, id: i32) -> alarms::Model {
    alarms::Entity::find_by_id(id)
        .one(db.as_ref())
        .await
        .expect("alarm query")
        .expect("alarms are closed, never deleted")
}

/// Deletes the project's row as deleting the project does: its environments
/// and deployments go with it, and its alarms stay, naming neither.
async fn delete_project_row(db: &Arc<DatabaseConnection>, project: &projects::Model) {
    let deleted = projects::Entity::delete_by_id(project.id)
        .exec(db.as_ref())
        .await
        .expect("project delete");
    assert_eq!(deleted.rows_affected, 1);
}

fn deleted_event(project: &projects::Model) -> ProjectDeletedJob {
    ProjectDeletedJob {
        project_id: project.id,
        project_name: project.name.clone(),
    }
}

fn environment_deleted_event(environment: &environments::Model) -> EnvironmentDeletedJob {
    EnvironmentDeletedJob {
        environment_id: environment.id,
        environment_name: environment.name.clone(),
        project_id: environment.project_id,
    }
}

/// Against the real schema: a project's deletion announces its environments
/// as deleted while they still exist, so that closes nothing, and the delete
/// then clears the project and environment of the alarms instead of removing
/// them. The project's deletion closes the alarms this listener raised, one
/// raised before the environments were announced and one raised after, and
/// nothing else. The neighbours survive: another project's alarm, and two
/// alarms of the deleted project that name nothing any more either, one of
/// another type and the failover listener's.
#[tokio::test]
async fn deleting_a_project_closes_only_the_alarms_raised_here_that_it_orphaned() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let notifications = Arc::new(RecordingNotifications::default());
    let queue = Arc::new(RecordingQueue::default());
    let alarm_service = Arc::new(AlarmService::new(
        db.clone(),
        notifications.clone(),
        queue.clone(),
    ));
    let listener = DeploymentFailureAlarms::new(
        db.clone(),
        alarm_service.clone(),
        Arc::new(NotificationPreferencesService::new(db.clone())),
    );
    let raise = |deployment: deployments::Model, environment: environments::Model| {
        let listener = &listener;
        let db = &db;
        async move {
            let outcome = listener
                .on_deployment_failed(&failed_event_of(&deployment, &environment))
                .await
                .expect("handled");
            assert_eq!(outcome, DeploymentFailureAlarmOutcome::Raised);
            newest_alarm(db).await
        }
    };

    let (shop, shop_environment, shop_failed) = project_with_failed_deployment(&db, "shop").await;
    let (_blog, blog_environment, blog_failed) = project_with_failed_deployment(&db, "blog").await;
    let raised_early = raise(shop_failed, shop_environment.clone()).await;
    let of_another_project = raise(blog_failed, blog_environment.clone()).await;
    // Two alarms about the project that are not this listener's.
    let about_shop = |alarm_type, title: &str, metadata| FireAlarmRequest {
        project_id: Some(shop.id),
        environment_id: Some(shop_environment.id),
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type,
        severity: AlarmSeverity::Critical,
        title: title.to_string(),
        message: "Not raised by the failed-deployment listener.".to_string(),
        metadata,
    };
    alarm_service
        .fire_alarm(about_shop(
            AlarmType::Outage,
            "Outage of shop/production",
            None,
        ))
        .await
        .expect("outage alarm");
    let of_another_type = newest_alarm(&db).await;
    alarm_service
        .fire_alarm(about_shop(
            AlarmType::DeploymentFailed,
            "Failover recovery of shop/production failed",
            Some(serde_json::json!({ "trigger": "failover_recovery" })),
        ))
        .await
        .expect("failover recovery alarm");
    let of_the_failover_listener = newest_alarm(&db).await;

    // The deletion announces the environment first, while it still exists:
    // nothing is closed.
    let closed = listener
        .on_environment_deleted(&environment_deleted_event(&shop_environment))
        .await
        .expect("handled");
    assert_eq!(closed, 0);
    // A failure still queued is handled before the rows are removed, and
    // raises its alarm after the environment's deletion was handled.
    let late = another_failed_deployment(&db, &shop_environment, "shop-late-failure").await;
    let raised_late = raise(late, shop_environment.clone()).await;

    delete_project_row(&db, &shop).await;
    for id in [
        raised_early,
        raised_late,
        of_another_type,
        of_the_failover_listener,
    ] {
        let orphaned = alarm(&db, id).await;
        assert_eq!(
            (
                orphaned.project_id,
                orphaned.environment_id,
                orphaned.status.as_str()
            ),
            (None, None, "firing"),
            "the delete clears what alarm {id} names and leaves it open"
        );
    }
    let sent_before = notifications.0.lock().expect("lock").len();

    listener
        .on_job(&Job::ProjectDeleted(deleted_event(&shop)))
        .await;

    for id in [raised_early, raised_late] {
        assert_eq!(alarm(&db, id).await.status, "resolved", "alarm {id}");
    }
    for (id, neighbour) in [
        (of_another_project, "another project's alarm"),
        (of_another_type, "an alarm of another type"),
        (of_the_failover_listener, "the failover listener's alarm"),
    ] {
        assert_eq!(alarm(&db, id).await.status, "firing", "{neighbour}");
    }
    let untouched = alarm(&db, of_another_project).await;
    assert_eq!(untouched.project_id, Some(blog_environment.project_id));
    assert_eq!(untouched.environment_id, Some(blog_environment.id));
    assert_eq!(
        notifications.0.lock().expect("lock").len(),
        sent_before,
        "nothing recovered, so no recovery notification"
    );
    let resolved_jobs = queue
        .0
        .lock()
        .expect("queue lock")
        .iter()
        .filter(|job| matches!(job, Job::AlarmResolved(_)))
        .count();
    assert_eq!(resolved_jobs, 2, "webhooks still hear that they closed");

    // Handled again, it finds nothing left to close.
    let closed = listener
        .on_project_deleted(&deleted_event(&shop))
        .await
        .expect("handled");
    assert_eq!(closed, 0);
}

/// The other order: the listener lags, and the project's rows are gone
/// before it handles the environment's deletion. That finds no alarm naming
/// the environment; the project's deletion, handled after it, closes the
/// alarm the delete orphaned.
#[tokio::test]
async fn a_project_deleted_before_its_environment_is_handled_still_closes_its_alarm() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let notifications = Arc::new(RecordingNotifications::default());
    let listener = listener(
        db.clone(),
        notifications.clone(),
        Arc::new(RecordingQueue::default()),
    );
    let (shop, environment, failed) = project_with_failed_deployment(&db, "shop").await;
    let outcome = listener
        .on_deployment_failed(&failed_event_of(&failed, &environment))
        .await
        .expect("handled");
    assert_eq!(outcome, DeploymentFailureAlarmOutcome::Raised);
    let raised = newest_alarm(&db).await;
    let sent_before = notifications.0.lock().expect("lock").len();

    delete_project_row(&db, &shop).await;
    let closed = listener
        .on_environment_deleted(&environment_deleted_event(&environment))
        .await
        .expect("handled");
    assert_eq!(closed, 0, "the alarm no longer names the environment");
    assert_eq!(alarm(&db, raised).await.status, "firing");

    let closed = listener
        .on_project_deleted_retrying(&deleted_event(&shop))
        .await
        .expect("handled");
    assert_eq!(closed, 1);
    assert_eq!(alarm(&db, raised).await.status, "resolved");
    assert_eq!(notifications.0.lock().expect("lock").len(), sent_before);
}

/// A database failure names the project whose deletion was being handled,
/// and is one worth trying again.
#[tokio::test]
async fn a_database_error_closing_a_deleted_projects_alarms_names_the_project() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection lost".into())])
            .into_connection(),
    );
    let error = listener(
        db,
        Arc::new(RecordingNotifications::default()),
        Arc::new(RecordingQueue::default()),
    )
    .on_project_deleted(&ProjectDeletedJob {
        project_id: 3,
        project_name: "shop".to_string(),
    })
    .await
    .expect_err("a database error is returned");
    assert!(error.is_transient(), "{error}");
    let message = error.to_string();
    assert!(message.contains("project 3"), "{message}");
    assert!(message.contains("connection lost"), "{message}");
}
