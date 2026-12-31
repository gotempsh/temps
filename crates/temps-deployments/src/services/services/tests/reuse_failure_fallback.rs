// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A promotion or rollback whose failure is committed and whose deployment
//! then cannot be read for the announcement: `DeploymentFailed` is still
//! published, with what the failing path knows without that read.

use super::super::reuse::FailedReuse;
use super::*;
use sea_orm::{DatabaseBackend, DbErr, MockDatabase, RuntimeErr};

/// What a failed deploy step can leave as the reason: it names a registry
/// address that carries a credential.
const REASON: &str = "Promotion artifact reuse failed for deployment 9: failed to pull \
                      https://deploy:s3cr3t-token@registry.example.test/team/app:v2: manifest \
                      unknown";

fn connection_reset() -> DbErr {
    DbErr::Conn(RuntimeErr::Internal("connection reset".into()))
}

/// Deployment 9 of project 3 in environment 7, as the write that failed it
/// returns it.
fn failed_deployment() -> deployments::Model {
    serde_json::from_value(serde_json::json!({
        "id": 9,
        "project_id": 3,
        "environment_id": 7,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "slug": "shop-9",
        "state": "failed",
        "cancelled_reason": REASON,
        "docker_socket_mounted": false,
    }))
    .expect("deployment fixture matches the entity")
}

fn assert_announced_without_the_row(announced: &[temps_core::DeploymentFailedJob], reason: &str) {
    let [event] = announced else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, 9);
    assert_eq!(event.project_id, 3);
    assert_eq!(event.environment_id, 7);
    assert_eq!(event.environment_name, "");
    let cause = crate::services::failure_classifier::describe_failure(Some(reason), Some(3))
        .expect("a reason is always classified")
        .title;
    assert_eq!(event.error_message.as_deref(), Some(cause.as_str()));
    let announced = format!("{event:?}");
    for private in ["s3cr3t-token", "registry.example.test", "https://"] {
        assert!(
            !announced.contains(private),
            "the event carries the classified cause, not the reason: {announced}"
        );
    }
}

/// The write that fails the deployment succeeds, and every read of it for
/// the announcement then fails. The three reads used to be the end of it:
/// the deployment showed as failed with no alarm, notification or webhook,
/// and nothing announces a deployment that is already failed. The failure
/// is announced from the row the write itself returned.
#[tokio::test]
async fn a_reuse_failure_that_cannot_be_read_again_is_still_announced(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![failed_deployment()]])
            .append_query_errors([connection_reset(), connection_reset(), connection_reset()])
            .into_connection(),
    );
    let service = create_deployment_service_for_test(db);
    let mut events = service.queue_service.subscribe();

    let recorded = service.record_reuse_failure(9, REASON).await?;

    assert!(recorded, "the write failed the deployment");
    assert_announced_without_the_row(&failures_published(&mut events).await, REASON);
    Ok(())
}

/// The same for a failure the completion job recorded itself, which is
/// announced from the job's context: the project and environment it ran for.
#[tokio::test]
async fn a_failure_the_completion_job_recorded_is_announced_when_it_cannot_be_read() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([connection_reset(), connection_reset(), connection_reset()])
            .into_connection(),
    );
    let service = create_deployment_service_for_test(db);
    let mut events = service.queue_service.subscribe();

    service
        .publish_reuse_failure(
            FailedReuse {
                deployment_id: 9,
                project_id: 3,
                environment_id: 7,
            },
            REASON,
        )
        .await;

    assert_announced_without_the_row(&failures_published(&mut events).await, REASON);
}

/// A deployment that is gone has nothing to announce: no event is made up
/// for it from what the failing path remembers.
#[tokio::test]
async fn a_reuse_failure_whose_deployment_is_gone_is_not_announced() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<(deployments::Model, environments::Model)>::new()])
            .into_connection(),
    );
    let service = create_deployment_service_for_test(db);
    let mut events = service.queue_service.subscribe();

    service
        .publish_reuse_failure(
            FailedReuse {
                deployment_id: 9,
                project_id: 3,
                environment_id: 7,
            },
            REASON,
        )
        .await;

    let announced = failures_published(&mut events).await;
    assert!(announced.is_empty(), "{announced:?}");
}
