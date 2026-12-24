// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A failure handled after a newer deployment of the environment succeeded
//! and was torn down again.

use super::*;
use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};

/// A deployment of `environment` newer than its failed one, `stopped`, that
/// became ready at `ready_at`.
async fn newer_stopped_deployment(
    db: &Arc<DatabaseConnection>,
    environment: &temps_entities::environments::Model,
    ready_at: Option<chrono::DateTime<chrono::Utc>>,
) -> deployments::Model {
    let now = chrono::Utc::now();
    deployments::ActiveModel {
        project_id: Set(environment.project_id),
        environment_id: Set(environment.id),
        slug: Set("shop-newer".to_string()),
        state: Set("stopped".to_string()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        ready_at: Set(ready_at),
        finished_at: Set(Some(now)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("newer deployment")
}

async fn alarms_of(db: &Arc<DatabaseConnection>, deployment_id: i32) -> Vec<alarms::Model> {
    alarms::Entity::find()
        .filter(alarms::Column::DeploymentId.eq(deployment_id))
        .all(db.as_ref())
        .await
        .expect("alarm query")
}

/// A newer deployment that succeeded and was torn down since is `stopped`,
/// which did not count as a success: an older deployment's failure handled
/// after that opened an alarm with nothing to fix, and no later success to
/// close it. The time it became ready proves it succeeded, and the failure
/// raises nothing.
#[tokio::test]
async fn a_failure_after_a_newer_deployment_that_succeeded_and_was_torn_down_raises_no_alarm() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment, failed) = failed_deployment_in(&db).await;
    newer_stopped_deployment(&db, &environment, Some(chrono::Utc::now())).await;

    let notifications = Arc::new(RecordingNotifications::default());
    let outcome = listener(
        db.clone(),
        notifications.clone(),
        Arc::new(RecordingQueue::default()),
    )
    .on_deployment_failed(&failed_event_of(&failed, &environment))
    .await
    .expect("handled");

    assert_eq!(outcome, DeploymentFailureAlarmOutcome::Superseded);
    let raised = alarms_of(&db, failed.id).await;
    assert!(raised.is_empty(), "{raised:?}");
    assert!(notifications.0.lock().expect("lock").is_empty());
}

/// Not every `stopped` deployment succeeded: one replaced before it ran is
/// `stopped` too, and was never ready. It proves nothing about the
/// environment, and the older failure still raises its alarm.
#[tokio::test]
async fn a_failure_after_a_newer_deployment_stopped_before_it_was_ready_raises_its_alarm() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment, failed) = failed_deployment_in(&db).await;
    newer_stopped_deployment(&db, &environment, None).await;

    let outcome = listener(
        db.clone(),
        Arc::new(RecordingNotifications::default()),
        Arc::new(RecordingQueue::default()),
    )
    .on_deployment_failed(&failed_event_of(&failed, &environment))
    .await
    .expect("handled");

    assert_eq!(outcome, DeploymentFailureAlarmOutcome::Raised);
    let raised = alarms_of(&db, failed.id).await;
    assert_eq!(raised.len(), 1, "{raised:?}");
}
